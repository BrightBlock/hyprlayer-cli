//! Shared helpers for integration tests. Cargo treats `tests/common/`
//! as test-support (not a separate test target) so each `tests/<x>.rs`
//! that does `mod common;` gets its own copy without spawning a binary.

#![allow(dead_code)]

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn hyprlayer_bin() -> &'static str {
    env!("CARGO_BIN_EXE_hyprlayer")
}

pub fn isolated_dirs() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let xdg = dir.path().to_path_buf();
    (dir, xdg)
}

pub fn write_opted_in_config(xdg: &Path) {
    write_config(
        xdg,
        serde_json::json!({
            "version": 4,
            "telemetry": {
                "mode": "anonymous",
                "installationId": "11111111-2222-3333-4444-555555555555",
                "deviceSalt": "deadbeefdeadbeefdeadbeefdeadbeef",
                "apiKeySource": "default",
                "lastFlush": 0,
                "lastConfigRefresh": 0,
            }
        }),
    );
}

pub fn write_opted_out_config(xdg: &Path) {
    // `installationId` makes auto-enroll see this as sticky-off
    // (explicit `telemetry off`) rather than a pristine install.
    write_config(
        xdg,
        serde_json::json!({
            "version": 4,
            "telemetry": {
                "mode": "off",
                "installationId": "deadbeef-dead-beef-dead-beefdeadbeef",
                "deviceSalt": "00000000000000000000000000000000",
                "apiKeySource": "default",
                "lastFlush": 0,
                "lastConfigRefresh": 0,
                "lastEnrollmentCheck": 9_999_999_999u64,
            }
        }),
    );
}

fn write_config(xdg: &Path, cfg: serde_json::Value) {
    let dir = xdg.join("hyprlayer");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.json"),
        serde_json::to_string_pretty(&cfg).unwrap(),
    )
    .unwrap();
}

/// macOS resolves `dirs::config_dir` to `~/Library/Application Support`
/// regardless of `XDG_CONFIG_HOME`; write to both layouts so the same
/// test passes on Linux and macOS.
pub fn write_config_in_both_layouts(xdg: &Path, opted_in: bool) {
    let writer = if opted_in {
        write_opted_in_config
    } else {
        write_opted_out_config
    };
    writer(xdg);
    let mac_root = xdg.join("Library").join("Application Support");
    std::fs::create_dir_all(&mac_root).unwrap();
    writer(&mac_root);
}

pub fn locate_spool(xdg: &Path) -> PathBuf {
    let candidates = [
        xdg.join("hyprlayer").join("telemetry").join("spool.jsonl"),
        xdg.join("Library")
            .join("Application Support")
            .join("hyprlayer")
            .join("telemetry")
            .join("spool.jsonl"),
    ];
    candidates
        .iter()
        .find(|p| p.exists())
        .cloned()
        .unwrap_or_else(|| candidates[0].clone())
}

pub fn read_spool_events(path: &Path) -> Vec<serde_json::Value> {
    let Ok(content) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    content
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("spool line must parse"))
        .collect()
}

pub fn run(xdg: &Path, args: &[&str]) -> std::process::Output {
    run_inner(xdg, None, args)
}

/// `run()` with the child's working directory pinned too.
///
/// Every agent registry's first search path is cwd-relative
/// (`./.claude/agents` and `./.codex/agents`), and cargo runs integration
/// tests with cwd set to
/// the manifest directory — so an isolated `HOME` alone does not isolate
/// target discovery. A developer whose checkout contains a `.claude/`
/// directory (which `.gitignore` ignores, so it is invisible to git) makes
/// `claude` resolve as installed and fails the default-target tests.
///
/// This is deliberately not folded into `run()`: `dispatch_instrumentation`
/// runs `thoughts status`, which resolves the current repo from cwd and
/// needs the real one.
pub fn run_in(xdg: &Path, cwd: &Path, args: &[&str]) -> std::process::Output {
    run_inner(xdg, Some(cwd), args)
}

/// Points every home and config lookup at `home`, the Windows profile included.
pub fn isolate<'a>(cmd: &'a mut Command, home: &Path) -> &'a mut Command {
    for var in [
        "HOME",
        "XDG_CONFIG_HOME",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
    ] {
        cmd.env(var, home);
    }
    cmd.env("GIT_CONFIG_GLOBAL", home.join(".gitconfig"))
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("CODEX_HOME", home.join(".codex"))
        // The desktop app sets it, also for tests started from there.
        .env_remove("HYPRLAYER_SKIP_AGENT_CHECK")
}

fn run_inner(xdg: &Path, cwd: Option<&Path>, args: &[&str]) -> std::process::Output {
    let mut cmd = Command::new(hyprlayer_bin());
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    isolate(&mut cmd, xdg)
        .args(args)
        // Keep the detached background `telemetry flush` from racing the
        // spool these tests assert on (and from POSTing to PostHog).
        .env("HYPRLAYER_DISABLE_BACKGROUND_FLUSH", "1")
        .env_remove("HYPRLAYER_TELEMETRY_KEY")
        .env_remove("HYPRLAYER_ORG_ID");
    cmd.output().expect("hyprlayer binary should be runnable")
}

/// Serves a version as a release on the returned `HYPRLAYER_TEST_GITHUB_PORT`.
pub fn publish(version: &str, generation: &Path) -> u16 {
    use sha2::{Digest, Sha256};
    use std::io::{BufRead, BufReader, Write};
    let mut sums = String::new();
    let mut files = std::collections::HashMap::new();
    for harness in ["claude", "codex"] {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut tar = tar::Builder::new(gz);
        for entry in std::fs::read_dir(generation.join(harness)).unwrap() {
            let entry = entry.unwrap();
            if entry.path().is_dir() {
                tar.append_dir_all(entry.file_name(), entry.path()).unwrap();
            } else {
                tar.append_path_with_name(entry.path(), entry.file_name())
                    .unwrap();
            }
        }
        let bytes = tar.into_inner().unwrap().finish().unwrap();
        let name = format!("hyprlayer-assets-{harness}-{version}.tar.gz");
        sums += &format!("{}  {name}\n", hex::encode(Sha256::digest(&bytes)));
        files.insert(name, bytes);
    }
    files.insert("SHA256SUMS".to_string(), sums.into_bytes());

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
            let request = lines.next().unwrap().unwrap();
            for line in lines {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            let name = request.split([' ', '/']).find(|w| files.contains_key(*w));
            let (code, body) = name.map_or((404, &[][..]), |name| (200, &files[name][..]));
            let head = format!(
                "HTTP/1.1 {code} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body);
        }
    });
    port
}

pub fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub fn sums<'a>(assets: impl IntoIterator<Item = (&'a str, &'a [u8])>) -> String {
    assets
        .into_iter()
        .map(|(name, bytes)| format!("{}  {name}\n", sha256(bytes)))
        .collect()
}

/// The live `assets/` tree, packed the way `scripts/build-asset-bundles.sh` does.
pub fn bundles() -> &'static [(String, Vec<u8>); 2] {
    static BUNDLES: OnceLock<[(String, Vec<u8>); 2]> = OnceLock::new();
    BUNDLES.get_or_init(|| ["claude", "codex"].map(|h| (bundle_name(h), pack(h))))
}

pub fn bundle_name(harness: &str) -> String {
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
