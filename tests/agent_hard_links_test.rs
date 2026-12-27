//! `ai reinstall` over hard-link fixtures, as Windows installs without Developer Mode.

#![cfg(unix)]

mod common;
use common::*;

use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const VERSION: &str = env!("CARGO_PKG_VERSION");

struct Sandbox {
    _dir: tempfile::TempDir,
    home: PathBuf,
    store: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let config = if cfg!(target_os = "macos") {
            home.join("Library/Application Support/hyprlayer")
        } else {
            home.join("hyprlayer")
        };
        fs::create_dir_all(&config).unwrap();
        let settings = serde_json::json!({
            "version": 4,
            "disableUpdateCheck": true,
            "telemetry": { "mode": "off", "installationId": "deadbeef-dead-beef-dead-beefdeadbeef" }
        });
        fs::write(config.join("config.json"), settings.to_string()).unwrap();
        Self {
            _dir: dir,
            store: config.join("agents"),
            home,
        }
    }

    /// The complete generation this binary wants, so reinstall stays offline.
    fn with_current_generation() -> Self {
        let sandbox = Self::new();
        sandbox.bundle(
            "claude",
            &[
                ("agents/a.md", "new a\n"),
                ("agents/b.md", "new b\n"),
                ("agents/c.md", "new c\n"),
                ("skills/code_review/SKILL.md", "review\n"),
            ],
        );
        sandbox.bundle("codex", &[("agents/a.toml", "name = \"new a\"\n")]);
        sandbox
    }

    fn bundle(&self, harness: &str, files: &[(&str, &str)]) {
        let root = self.store.join(VERSION).join(harness);
        let listed: Vec<_> = files
            .iter()
            .map(|(relative, body)| {
                write(&root.join(relative), body);
                serde_json::json!({ "path": relative, "sha256": hex::encode(Sha256::digest(body)) })
            })
            .collect();
        let manifest = serde_json::json!({
            "version": VERSION,
            "harness": harness,
            "min_cli_version": "1.6.0",
            "files": listed,
        });
        write(&root.join("manifest.json"), &manifest.to_string());
    }

    /// Puts `body` in the store at `stored` and hard-links it at `live`.
    fn hard_link(&self, stored: &str, body: &str, live: &str) -> u64 {
        let stored = self.store.join(stored);
        write(&stored, body);
        link(&stored, &self.home.join(live))
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(hyprlayer_bin());
        isolate(&mut cmd, &self.home)
            .current_dir(&self.home)
            .args(args)
            .env("HYPRLAYER_DISABLE_BACKGROUND_FLUSH", "1")
            .env_remove("HYPRLAYER_TELEMETRY_KEY")
            .env_remove("HYPRLAYER_ORG_ID")
            .output()
            .unwrap()
    }

    fn read(&self, live: &str) -> String {
        fs::read_to_string(self.home.join(live)).unwrap()
    }

    fn is_symlink(&self, live: &str) -> bool {
        self.home.join(live).is_symlink()
    }

    fn inode(&self, live: &str) -> u64 {
        fs::symlink_metadata(self.home.join(live)).unwrap().ino()
    }
}

fn write(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

fn link(from: &Path, to: &Path) -> u64 {
    fs::create_dir_all(to.parent().unwrap()).unwrap();
    fs::hard_link(from, to).unwrap();
    fs::metadata(to).unwrap().ino()
}

fn text(out: &Output) -> String {
    format!(
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn an_update_replaces_and_removes_hard_links_to_earlier_copies() {
    let sandbox = Sandbox::with_current_generation();
    sandbox.hard_link("0.0.1/claude/agents/a.md", "old a\n", ".claude/agents/a.md");
    sandbox.hard_link(
        ".hyprlayer-generation-x1/claude/agents/b.md",
        "old b\n",
        ".claude/agents/b.md",
    );
    sandbox.hard_link(
        ".hyprlayer-activation-x2/previous/claude/agents/c.md",
        "old c\n",
        ".claude/agents/c.md",
    );
    sandbox.hard_link(
        "0.0.1/codex/agents/a.toml",
        "name = \"old a\"\n",
        ".codex/agents/a.toml",
    );
    sandbox.hard_link(
        "0.0.1/claude/agents/gone.md",
        "old gone\n",
        ".claude/agents/gone.md",
    );

    let out = sandbox.run(&["ai", "reinstall"]);

    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(sandbox.read(".claude/agents/a.md"), "new a\n");
    assert_eq!(sandbox.read(".claude/agents/b.md"), "new b\n");
    assert_eq!(sandbox.read(".claude/agents/c.md"), "new c\n");
    assert_eq!(sandbox.read(".codex/agents/a.toml"), "name = \"new a\"\n");
    assert!(!sandbox.home.join(".claude/agents/gone.md").exists());
}

#[test]
fn current_hard_links_are_healthy_and_left_in_place() {
    let sandbox = Sandbox::with_current_generation();
    let current = |relative: &str| sandbox.store.join(VERSION).join(relative);
    let links = [
        ("claude/agents/a.md", ".claude/agents/a.md"),
        ("claude/agents/b.md", ".claude/agents/b.md"),
        ("claude/agents/c.md", ".claude/agents/c.md"),
        ("codex/agents/a.toml", ".codex/agents/a.toml"),
    ];
    let before: Vec<u64> = links
        .iter()
        .map(|(stored, live)| link(&current(stored), &sandbox.home.join(live)))
        .collect();

    let out = sandbox.run(&["ai", "reinstall"]);
    assert!(out.status.success(), "{}", text(&out));
    for ((_, live), inode) in links.iter().zip(before) {
        assert!(!sandbox.is_symlink(live), "{live} was relinked");
        assert_eq!(sandbox.inode(live), inode, "{live} was replaced");
    }

    let status = sandbox.run(&["ai", "status", "--json"]);
    let json: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(json["installed"], true, "{}", text(&status));
}

#[test]
fn a_persons_files_are_never_taken_for_hyprlayers() {
    let sandbox = Sandbox::with_current_generation();
    // Their own file at a shipped name.
    write(&sandbox.home.join(".claude/agents/a.md"), "mine\n");
    // Their hard link to a store file, under a name the store doesn't use for it.
    let renamed = sandbox.hard_link(
        "0.0.1/claude/agents/old.md",
        "old\n",
        ".claude/agents/renamed.md",
    );
    let misnamed = link(
        &sandbox.store.join("0.0.1/claude/agents/old.md"),
        &sandbox.home.join(".claude/agents/b.md"),
    );
    // Their symlink to their own hard link of a store file.
    sandbox.hard_link("0.0.1/claude/agents/c.md", "old c\n", "dotfiles/c.md");
    symlink(
        sandbox.home.join("dotfiles/c.md"),
        sandbox.home.join(".claude/agents/c.md"),
    )
    .unwrap();
    // A store copy that can't be read proves nothing.
    let locked = sandbox.hard_link(
        "0.0.2/claude/agents/locked.md",
        "locked\n",
        ".claude/agents/locked.md",
    );
    let unreadable = sandbox.store.join("0.0.2");
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();

    let out = sandbox.run(&["ai", "reinstall"]);
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o755)).unwrap();

    assert!(!out.status.success(), "{}", text(&out));
    assert_eq!(sandbox.read(".claude/agents/a.md"), "mine\n");
    assert_eq!(sandbox.inode(".claude/agents/renamed.md"), renamed);
    assert_eq!(sandbox.inode(".claude/agents/b.md"), misnamed);
    assert_eq!(
        fs::read_link(sandbox.home.join(".claude/agents/c.md")).unwrap(),
        sandbox.home.join("dotfiles/c.md")
    );
    assert_eq!(sandbox.inode(".claude/agents/locked.md"), locked);
}

#[test]
fn a_later_failure_puts_replaced_hard_links_back() {
    let sandbox = Sandbox::with_current_generation();
    let old = sandbox.hard_link("0.0.1/claude/agents/a.md", "old a\n", ".claude/agents/a.md");
    // The last farm can only remove, and its folder refuses.
    let skills = sandbox.home.join(".codex/skills");
    fs::create_dir_all(&skills).unwrap();
    symlink(
        sandbox
            .store
            .join(VERSION)
            .join("claude/skills/code_review"),
        skills.join("code_review"),
    )
    .unwrap();
    symlink(
        sandbox.store.join("0.0.1/claude/skills/dropped"),
        skills.join("dropped"),
    )
    .unwrap();
    fs::set_permissions(&skills, fs::Permissions::from_mode(0o555)).unwrap();

    let out = sandbox.run(&["ai", "reinstall"]);
    fs::set_permissions(&skills, fs::Permissions::from_mode(0o755)).unwrap();

    assert!(!out.status.success(), "{}", text(&out));
    // It failed at the last farm, after the earlier ones were applied.
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(".codex/skills"),
        "{}",
        text(&out)
    );
    assert!(!sandbox.is_symlink(".claude/agents/a.md"));
    assert_eq!(sandbox.inode(".claude/agents/a.md"), old);
    assert!(!sandbox.home.join(".claude/agents/b.md").exists());
}

/// Only a download replaces a generation of the same version.
#[test]
#[ignore = "downloads the 1.6.5 bundle from GitHub"]
fn a_same_version_reinstall_moves_every_hard_link_to_the_new_copy() {
    // A published release, so a version bump doesn't break the test.
    const RELEASE: &str = "1.6.5";
    let args = ["ai", "reinstall", "--force", "--version", RELEASE];
    let sandbox = Sandbox::new();
    let first = sandbox.run(&args);
    assert!(first.status.success(), "{}", text(&first));

    let generation = sandbox.store.join(RELEASE);
    let agents = [
        (
            "claude/agents/codebase-locator.md",
            ".claude/agents/codebase-locator.md",
        ),
        (
            "claude/agents/codebase-analyzer.md",
            ".claude/agents/codebase-analyzer.md",
        ),
    ];
    for (stored, live) in agents {
        fs::remove_file(sandbox.home.join(live)).unwrap();
        link(&generation.join(stored), &sandbox.home.join(live));
    }
    let original = sandbox.read(agents[0].1);
    fs::write(sandbox.home.join(agents[0].1), "edited through the link\n").unwrap();

    let second = sandbox.run(&args);

    assert!(second.status.success(), "{}", text(&second));
    assert_eq!(sandbox.read(agents[0].1), original);
    for (stored, live) in agents {
        assert_eq!(
            fs::metadata(sandbox.home.join(live)).unwrap().ino(),
            fs::metadata(generation.join(stored)).unwrap().ino(),
            "{live} is still on the replaced copy"
        );
    }
}
