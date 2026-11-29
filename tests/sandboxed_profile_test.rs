//! A sandboxed `HOME`/`USERPROFILE`/`APPDATA` must hold every path the CLI
//! resolves, `~` included. On Windows `dirs` ignored them (#48).

mod common;
use common::*;

use std::path::Path;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn assert_inside(profile: &Path, path: &str) {
    assert!(
        Path::new(path).starts_with(profile),
        "{path} is outside the sandboxed profile {}",
        profile.display()
    );
}

#[test]
fn ai_status_resolves_the_store_and_platform_links_inside_the_profile() {
    let (_dir, profile) = isolated_dirs();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    // A fresh `lastAgentCheck` keeps the startup ensure from linking anything.
    let config = serde_json::json!({
        "version": 4,
        "lastAgentCheck": now,
        "agentsPinnedVersion": "9.9.9",
        "disableUpdateCheck": true,
        "telemetry": { "mode": "off", "installationId": "deadbeef-dead-beef-dead-beefdeadbeef",
            "deviceSalt": "00000000000000000000000000000000", "apiKeySource": "default",
            "lastFlush": 0, "lastConfigRefresh": 0, "lastEnrollmentCheck": 9_999_999_999u64 }
    });
    std::fs::write(profile.join("status.json"), config.to_string()).unwrap();

    // `~/status.json` exists only in the sandbox, so the pin proves `~` expanded there.
    let out = run_in(
        &profile,
        &profile,
        &["ai", "status", "--json", "--config-file", "~/status.json"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let status: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(status["pinnedVersion"], "9.9.9", "{status}");
    assert_inside(&profile, status["location"].as_str().unwrap());
    for platform in status["platforms"].as_array().unwrap() {
        assert_inside(&profile, platform["location"].as_str().unwrap());
    }
}

#[test]
fn thoughts_init_writes_the_tilde_repo_and_platform_links_inside_the_profile() {
    let (_dir, profile) = isolated_dirs();
    // Init commits into the new thoughts repo.
    std::fs::write(
        profile.join(".gitconfig"),
        "[user]\n\tname = sandbox\n\temail = sandbox@example.com\n",
    )
    .unwrap();
    let code = profile.join("code");
    std::fs::create_dir_all(&code).unwrap();
    let git = isolate(&mut Command::new("git"), &profile)
        .args(["init", "--quiet"])
        .current_dir(&code)
        .status()
        .unwrap();
    assert!(git.success());
    let config = serde_json::json!({
        "version": 4,
        "disableUpdateCheck": true,
        "thoughts": { "user": "sandbox", "backend": { "kind": "git",
            "thoughtsRepo": "~/thoughts", "reposDir": "repos", "globalDir": "global" } },
        "telemetry": { "mode": "off", "installationId": "deadbeef-dead-beef-dead-beefdeadbeef",
            "deviceSalt": "00000000000000000000000000000000", "apiKeySource": "default",
            "lastFlush": 0, "lastConfigRefresh": 0, "lastEnrollmentCheck": 9_999_999_999u64 }
    });
    let config_path = profile.join("thoughts.json");
    std::fs::write(&config_path, config.to_string()).unwrap();

    let out = run_in(
        &profile,
        &code,
        &[
            "thoughts",
            "init",
            "--yes",
            "--force",
            "--directory",
            "code",
            "--config-file",
            config_path.to_str().unwrap(),
        ],
    );
    assert!(
        out.status.success(),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(profile.join("thoughts").join("repos").join("code").is_dir());
    assert!(profile.join("thoughts").join("global").is_dir());
    // Init downloads the agent bundle: its links must land in the sandbox too.
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(profile.join(".claude").is_dir(), "{stderr}");
    assert!(profile.join(".codex").is_dir(), "{stderr}");
}
