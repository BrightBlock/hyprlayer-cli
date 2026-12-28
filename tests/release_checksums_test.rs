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

struct Run {
    ok: bool,
    stdout: String,
    stderr: String,
}

/// Runs `exe` against `github` in a throwaway home and records what happened.
fn run_against(github: &GitHub, case: &str, exe: &Path, home: &Path, args: &[&str]) -> Run {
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
    let Output {
        status,
        stdout,
        stderr,
    } = cmd.output().unwrap();
    let run = Run {
        ok: status.success(),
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
    let github = GitHub::start();
    github.latest_is("99.0.0");
    github.asset("99.0.0", name, reply(200, NEW_BINARY));
    github.asset(
        "99.0.0",
        "SHA256SUMS",
        reply(200, sums([(name, NEW_BINARY)])),
    );

    let (_dir, exe, run) = self_update(&github, "update installed", &[]);

    assert!(run.ok, "{}", run.stderr);
    assert_eq!(std::fs::read(exe).unwrap(), NEW_BINARY);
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
    let github = GitHub::start();
    github.latest_is("99.0.0");
    github.asset("99.0.0", name, reply(200, NEW_BINARY));
    github.api_release("99.0.0", reply(200, api_body([(name, NEW_BINARY)])));

    let (_dir, exe, run) = self_update(&github, "update older release", &[]);

    assert!(run.ok, "{}", run.stderr);
    assert_eq!(std::fs::read(exe).unwrap(), NEW_BINARY);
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
    serve("99.0.0", name, NEW_BINARY.to_vec());
    serve(
        "99.0.0",
        "SHA256SUMS",
        sums([(name, NEW_BINARY)]).into_bytes(),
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
    assert_eq!(std::fs::read(exe).unwrap(), NEW_BINARY);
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
