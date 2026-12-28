//! `ai status --json` and `ai resolve` over a local store, so nothing is downloaded.

#![cfg(unix)]

mod common;
use common::*;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Ships two agents this binary's own version doesn't.
const OTHER: &str = "0.0.2";

struct Sandbox {
    _dir: tempfile::TempDir,
    home: PathBuf,
    config: PathBuf,
}

impl Sandbox {
    /// Nothing at all in the home folder.
    fn empty() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let config = if cfg!(target_os = "macos") {
            home.join("Library/Application Support/hyprlayer")
        } else {
            home.join("hyprlayer")
        };
        Self {
            _dir: dir,
            home,
            config,
        }
    }

    fn configured() -> Self {
        let sandbox = Self::empty();
        sandbox.write_config(json!({
            "version": 4,
            "disableUpdateCheck": true,
            "telemetry": { "mode": "off", "installationId": "deadbeef-dead-beef-dead-beefdeadbeef" }
        }));
        sandbox
    }

    /// The generation this binary wants, not yet linked.
    fn downloaded() -> Self {
        let sandbox = Self::configured();
        sandbox.bundle(
            "claude",
            &[
                ("agents/a.md", "our a\n"),
                ("agents/b.md", "our b\n"),
                ("skills/code_review/SKILL.md", "review\n"),
                ("skills/commit/SKILL.md", "commit\n"),
            ],
        );
        sandbox.bundle("codex", &[("agents/a.toml", "name = \"our a\"\n")]);
        sandbox
    }

    /// `downloaded`, plus `OTHER` and a file of theirs at each name only it ships.
    fn with_conflicts_only_in_other() -> Self {
        let sandbox = Self::downloaded();
        sandbox.bundle_at(
            OTHER,
            "claude",
            &[
                ("agents/a.md", "other a\n"),
                ("agents/c.md", "other c\n"),
                ("agents/d.md", "other d\n"),
                ("skills/commit/SKILL.md", "other commit\n"),
            ],
        );
        sandbox.bundle_at(OTHER, "codex", &[("agents/a.toml", "name = \"other a\"\n")]);
        sandbox.write(".claude/agents/c.md", "my c\n");
        sandbox.write(".claude/agents/d.md", "my d\n");
        sandbox
    }

    fn bundle(&self, harness: &str, files: &[(&str, &str)]) {
        self.bundle_at(VERSION, harness, files);
    }

    fn bundle_at(&self, version: &str, harness: &str, files: &[(&str, &str)]) {
        let root = self.config.join("agents").join(version).join(harness);
        let listed: Vec<_> = files
            .iter()
            .map(|(relative, body)| {
                write(&root.join(relative), body);
                json!({ "path": relative, "sha256": hex::encode(Sha256::digest(body)) })
            })
            .collect();
        let manifest = json!({
            "version": version,
            "harness": harness,
            "min_cli_version": "1.6.0",
            "files": listed,
        });
        write(&root.join("manifest.json"), &manifest.to_string());
    }

    fn store(&self) -> PathBuf {
        self.config.join("agents").join(VERSION)
    }

    fn write_config(&self, value: Value) {
        write(&self.config.join("config.json"), &value.to_string());
    }

    fn read_config(&self) -> Value {
        serde_json::from_str(&fs::read_to_string(self.config.join("config.json")).unwrap()).unwrap()
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.home.join(relative)
    }

    fn str(&self, relative: &str) -> String {
        self.path(relative).display().to_string()
    }

    fn write(&self, relative: &str, body: &str) {
        write(&self.path(relative), body);
    }

    fn read(&self, relative: &str) -> String {
        fs::read_to_string(self.path(relative)).unwrap()
    }

    fn is_link_to_store(&self, relative: &str) -> bool {
        fs::read_link(self.path(relative)).is_ok_and(|target| target.starts_with(&self.config))
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_with(&[], args)
    }

    fn run_with(&self, env: &[(&str, &str)], args: &[&str]) -> Output {
        let mut cmd = Command::new(hyprlayer_bin());
        isolate(&mut cmd, &self.home)
            .envs(env.iter().copied())
            .current_dir(&self.home)
            .args(args)
            .env("HYPRLAYER_DISABLE_BACKGROUND_FLUSH", "1")
            .env_remove("HYPRLAYER_TELEMETRY_KEY")
            .env_remove("HYPRLAYER_ORG_ID")
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> Output {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}\n{}", text(&out));
        out
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.ok(args);
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}\n{}", text(&out)))
    }

    fn status(&self) -> Value {
        self.json(&["ai", "status", "--json", "--read-only"])
    }

    fn resolve(&self, flags: &[(&str, &str)]) -> Output {
        let paths: Vec<String> = flags.iter().map(|(_, path)| self.str(path)).collect();
        let mut args = vec!["ai", "resolve", "--json"];
        for ((flag, _), path) in flags.iter().zip(&paths) {
            args.push(flag);
            args.push(path);
        }
        self.run(&args)
    }

    fn resolved(&self, flags: &[(&str, &str)]) -> Value {
        let out = self.resolve(flags);
        assert!(out.status.success(), "{}", text(&out));
        serde_json::from_slice(&out.stdout).unwrap()
    }

    /// Runs the first command an error message gives a line of its own that starts like this.
    fn follow(&self, printed: &str, start: &str, path: &str) -> Output {
        let command = commands(printed)
            .find(|line| line.starts_with(start))
            .unwrap_or_else(|| panic!("no {start:?} in {printed}"));
        let path = self.str(path);
        let args: Vec<&str> = command
            .split(' ')
            .skip(1)
            .map(|word| match word {
                "\"<path>\"" => &path,
                word => word.trim_matches('"'),
            })
            .collect();
        self.ok(&args)
    }

    /// Their own link from `live` to a folder of this version in the store.
    fn link_into_store(&self, live: &str, stored: &str) {
        let live = self.path(live);
        fs::create_dir_all(live.parent().unwrap()).unwrap();
        symlink(self.store().join(stored), live).unwrap();
    }

    fn pin(&self) -> Value {
        self.read_config()["agentsPinnedVersion"].clone()
    }

    /// Every entry below home: bytes, link targets and modification times.
    fn snapshot(&self) -> BTreeMap<PathBuf, String> {
        fn visit(dir: &Path, out: &mut BTreeMap<PathBuf, String>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let meta = fs::symlink_metadata(&path).unwrap();
                let value = if meta.is_symlink() {
                    format!("link {}", fs::read_link(&path).unwrap().display())
                } else if meta.is_dir() {
                    visit(&path, out);
                    "dir".to_string()
                } else {
                    format!(
                        "file {:?} {:?}",
                        meta.modified().unwrap(),
                        fs::read(&path).unwrap()
                    )
                };
                out.insert(path, value);
            }
        }
        let mut out = BTreeMap::new();
        visit(&self.home, &mut out);
        out
    }

    /// Makes the last link folder fail, after every earlier link has been made.
    fn break_last_folder(&self) -> Locked {
        let skills = self.path(".codex/skills");
        fs::create_dir_all(&skills).unwrap();
        for name in ["code_review", "commit"] {
            symlink(
                self.store().join("claude/skills").join(name),
                skills.join(name),
            )
            .unwrap();
        }
        symlink(
            self.config.join("agents/0.0.1/claude/skills/dropped"),
            skills.join("dropped"),
        )
        .unwrap();
        Locked::new(skills)
    }

    fn backups(&self) -> Vec<PathBuf> {
        let Ok(entries) = fs::read_dir(self.config.join("agent-backups")) else {
            return Vec::new();
        };
        entries.map(|entry| entry.unwrap().path()).collect()
    }
}

/// A path that refuses changes, or reads too, until dropped.
struct Locked(PathBuf);

impl Locked {
    fn new(path: PathBuf) -> Self {
        Self::with_mode(path, 0o555)
    }

    fn unreadable(path: PathBuf) -> Self {
        Self::with_mode(path, 0o000)
    }

    fn with_mode(path: PathBuf, mode: u32) -> Self {
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        Self(path)
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
    }
}

fn write(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

fn text(out: &Output) -> String {
    format!(
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn linked(status: &Value) -> Vec<(String, bool)> {
    status["providers"]
        .as_array()
        .unwrap_or_else(|| panic!("no providers: {status}"))
        .iter()
        .map(|p| {
            (
                p["id"].as_str().unwrap().to_string(),
                p["linked"].as_bool().unwrap(),
            )
        })
        .collect()
}

fn providers(values: [bool; 4]) -> Vec<(String, bool)> {
    ["claude", "codex", "opencode", "antigravity"]
        .iter()
        .zip(values)
        .map(|(id, value)| (id.to_string(), value))
        .collect()
}

fn conflict(path: String, provider: &str, affects: &[&str], kind: &str, kept: bool) -> Value {
    json!({ "path": path, "provider": provider, "affects": affects, "kind": kind, "kept": kept })
}

#[test]
fn status_lists_four_providers_and_the_same_two_platforms() {
    let sandbox = Sandbox::downloaded();
    sandbox.ok(&["ai", "reinstall"]);

    let status = sandbox.status();

    assert_eq!(linked(&status), providers([true; 4]), "{status}");
    assert_eq!(status["providers"][3]["name"], "Antigravity");
    assert_eq!(status["conflicts"], json!([]));
    assert_eq!(status["installed"], true);
    assert_eq!(
        status["platforms"],
        json!([
            { "id": "claude", "name": "Claude Code", "installed": true, "location": sandbox.str(".claude") },
            { "id": "codex", "name": "Codex", "installed": true, "location": sandbox.str(".codex") },
        ])
    );
}

#[test]
fn nothing_is_linked_or_in_conflict_before_the_bundle_is_downloaded() {
    let sandbox = Sandbox::configured();
    sandbox.write(".claude/agents/adjudicator.md", "mine\n");

    let status = sandbox.status();

    assert_eq!(linked(&status), providers([false; 4]), "{status}");
    assert_eq!(status["conflicts"], json!([]));
}

#[test]
fn read_only_on_an_empty_home_writes_nothing() {
    let sandbox = Sandbox::empty();

    let status = sandbox.status();

    assert_eq!(status["conflicts"], json!([]));
    assert_eq!(sandbox.snapshot(), BTreeMap::new());
}

#[test]
fn read_only_leaves_an_old_config_and_a_missing_link_alone() {
    let sandbox = Sandbox::downloaded();
    // Version 3 is migrated on load, and recording telemetry spools after a command.
    sandbox.write_config(json!({
        "version": 3,
        "agentsKept": ["/gone"],
        "telemetry": {
            "mode": "anonymous",
            "installationId": "11111111-2222-3333-4444-555555555555",
            "deviceSalt": "deadbeefdeadbeefdeadbeefdeadbeef",
            "apiKeySource": "default",
            "lastFlush": 0,
            "lastConfigRefresh": 0
        }
    }));
    let before = sandbox.snapshot();

    let status = sandbox.status();

    assert_eq!(status["installed"], false);
    assert_eq!(sandbox.snapshot(), before);
}

/// The commands a message gives a line of their own.
fn commands(message: &str) -> impl Iterator<Item = &str> {
    message.lines().filter_map(|line| line.strip_prefix("    "))
}

fn with_personal_files() -> Sandbox {
    let sandbox = Sandbox::downloaded();
    sandbox.write(".agents/skills/commit/SKILL.md", "my codex commit\n");
    sandbox.write(".claude/agents/a.md", "my a\n");
    sandbox.write(".claude/skills/commit/SKILL.md", "my commit\n");
    sandbox.write(".claude/skills/commit/notes.txt", "notes\n");
    sandbox.write("dotfiles/a.toml", "name = \"mine\"\n");
    fs::create_dir_all(sandbox.path(".codex/agents")).unwrap();
    symlink(
        sandbox.path("dotfiles/a.toml"),
        sandbox.path(".codex/agents/a.toml"),
    )
    .unwrap();
    // Never a conflict.
    sandbox.write(".claude/settings.json", "{}\n");
    sandbox
}

#[test]
fn conflicts_name_their_owner_and_every_provider_that_reads_them() {
    let sandbox = with_personal_files();
    // Links everything else and reports the set as incomplete.
    assert!(!sandbox.run(&["ai", "reinstall"]).status.success());

    let status = sandbox.status();

    assert_eq!(
        status["conflicts"],
        json!([
            conflict(
                sandbox.str(".agents/skills/commit"),
                "codex",
                &["codex", "opencode", "antigravity"],
                "folder",
                false
            ),
            conflict(
                sandbox.str(".claude/agents/a.md"),
                "claude",
                &["claude"],
                "file",
                false
            ),
            conflict(
                sandbox.str(".claude/skills/commit"),
                "claude",
                &["claude", "opencode"],
                "folder",
                false
            ),
            conflict(
                sandbox.str(".codex/agents/a.toml"),
                "codex",
                &["codex"],
                "link",
                false
            ),
        ])
    );
    assert_eq!(linked(&status), providers([false; 4]));
}

#[test]
fn the_terminal_names_each_open_conflict_and_how_to_settle_it() {
    let sandbox = with_personal_files();
    // The first plain status runs the startup check, which reports the conflicts.
    let startup = sandbox.ok(&["ai", "status"]);
    let reinstall = sandbox.run(&["ai", "reinstall"]);
    assert!(!reinstall.status.success(), "{}", text(&reinstall));
    for out in [&startup, &reinstall] {
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("hyprlayer ai resolve"),
            "{}",
            text(out)
        );
    }
    let a = sandbox.str(".claude/agents/a.md");
    let others = [
        sandbox.str(".agents/skills/commit"),
        sandbox.str(".claude/skills/commit"),
        sandbox.str(".codex/agents/a.toml"),
    ];
    let status = || String::from_utf8(sandbox.ok(&["ai", "status"]).stdout).unwrap();
    let lists = |out: &str, path: &str| out.lines().any(|line| line.trim() == path);

    let open = status();
    assert!(lists(&open, &a), "{open}");
    assert!(others.iter().all(|path| lists(&open, path)), "{open}");
    assert!(
        open.contains("hyprlayer ai resolve --replace \"<path>\""),
        "{open}"
    );
    assert!(open.contains("--keep \"<path>\""), "{open}");

    sandbox.resolved(&[("--keep", ".claude/agents/a.md")]);
    let one_kept = status();
    assert!(!lists(&one_kept, &a), "{one_kept}");
    assert!(lists(&one_kept, &others[0]), "{one_kept}");

    sandbox.resolved(&[
        ("--keep", ".agents/skills/commit"),
        ("--keep", ".claude/skills/commit"),
        ("--replace", ".codex/agents/a.toml"),
    ]);
    let settled = status();
    assert!(settled.contains("installed"), "{settled}");
    assert!(!settled.contains("onflict"), "{settled}");
    assert!(!settled.contains("resolve"), "{settled}");
}

#[test]
fn a_replaced_file_and_skill_folder_are_backed_up_and_linked() {
    let sandbox = with_personal_files();
    assert!(!sandbox.run(&["ai", "reinstall"]).status.success());

    let out = sandbox.resolved(&[
        ("--replace", ".claude/agents/a.md"),
        ("--replace", ".claude/skills/commit"),
        ("--replace", ".agents/skills/commit"),
        ("--replace", ".codex/agents/a.toml"),
    ]);

    assert_eq!(out["installed"], true, "{out}");
    assert_eq!(out["conflicts"], json!([]));
    assert_eq!(out["kept"], json!([]));
    let [backup] = sandbox.backups().try_into().expect("one folder per call");
    // Sorted by path, like `conflicts`.
    let replaced: Vec<Value> = [
        ".agents/skills/commit",
        ".claude/agents/a.md",
        ".claude/skills/commit",
        ".codex/agents/a.toml",
    ]
    .iter()
    .map(|path| json!({ "path": sandbox.str(path), "backup": backup.join(path).display().to_string() }))
    .collect();
    assert_eq!(out["replaced"], json!(replaced));
    let read = |relative: &str| fs::read_to_string(backup.join(relative)).unwrap();
    assert_eq!(read(".claude/agents/a.md"), "my a\n");
    assert_eq!(read(".claude/skills/commit/SKILL.md"), "my commit\n");
    assert_eq!(read(".claude/skills/commit/notes.txt"), "notes\n");
    assert_eq!(read(".agents/skills/commit/SKILL.md"), "my codex commit\n");
    assert_eq!(
        fs::read_link(backup.join(".codex/agents/a.toml")).unwrap(),
        sandbox.path("dotfiles/a.toml")
    );
    assert_eq!(sandbox.read("dotfiles/a.toml"), "name = \"mine\"\n");
    assert_eq!(sandbox.read(".claude/agents/a.md"), "our a\n");
    assert_eq!(sandbox.read(".claude/skills/commit/SKILL.md"), "commit\n");
    assert!(sandbox.is_link_to_store(".agents/skills/commit"));
    // Nothing is left beside the originals.
    let mut left: Vec<_> = fs::read_dir(sandbox.path(".claude/skills"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(left, ["code_review", "commit"]);

    let again = sandbox.resolve(&[("--replace", ".claude/agents/a.md")]);
    assert_eq!(again.status.code(), Some(1), "{}", text(&again));
}

#[test]
fn replacing_without_a_backup_removes_the_file_once_linked() {
    let sandbox = with_personal_files();

    let out = sandbox.json(&[
        "ai",
        "resolve",
        "--json",
        "--no-backup",
        "--replace",
        &sandbox.str(".claude/skills/commit"),
    ]);

    assert_eq!(out["replaced"][0]["backup"], Value::Null, "{out}");
    assert!(sandbox.backups().is_empty());
    assert!(sandbox.is_link_to_store(".claude/skills/commit"));
}

#[test]
fn two_calls_in_the_same_second_keep_both_backups() {
    let sandbox = with_personal_files();

    let first = sandbox.resolved(&[("--replace", ".claude/agents/a.md")]);
    fs::remove_file(sandbox.path(".claude/agents/a.md")).unwrap();
    sandbox.write(".claude/agents/a.md", "my second a\n");
    let second = sandbox.resolved(&[("--replace", ".claude/agents/a.md")]);

    let read =
        |out: &Value| fs::read_to_string(out["replaced"][0]["backup"].as_str().unwrap()).unwrap();
    assert_eq!(read(&first), "my a\n");
    assert_eq!(read(&second), "my second a\n");
}

#[test]
fn a_link_that_cannot_be_made_puts_everything_back() {
    let sandbox = with_personal_files();
    let _locked = sandbox.break_last_folder();
    let before = sandbox.snapshot();

    for no_backup in [false, true] {
        let mut args = vec!["ai", "resolve", "--json"];
        let paths = [
            sandbox.str(".claude/agents/a.md"),
            sandbox.str(".claude/skills/commit"),
            sandbox.str(".agents/skills/commit"),
        ];
        args.extend([
            "--replace",
            &paths[0],
            "--replace",
            &paths[1],
            "--keep",
            &paths[2],
        ]);
        if no_backup {
            args.push("--no-backup");
        }

        let out = sandbox.run(&args);

        assert_eq!(out.status.code(), Some(1), "{}", text(&out));
        assert!(out.stdout.is_empty(), "{}", text(&out));
        // It failed at the last folder, after the replaced paths were linked.
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(".codex/skills"),
            "{}",
            text(&out)
        );
        let mut after = sandbox.snapshot();
        after.retain(|path, _| !path.ends_with(".agents.lock"));
        assert_eq!(after, before);
    }
}

#[test]
fn a_failure_after_the_backups_are_made_puts_everything_back() {
    let sandbox = with_personal_files();
    fs::create_dir_all(sandbox.config.join("agent-backups")).unwrap();
    write(&sandbox.config.join(".agents.lock"), "");
    // The config, saved last, can no longer be written.
    let _locked = Locked::new(sandbox.config.clone());
    let before = sandbox.snapshot();

    let out = sandbox.resolve(&[
        ("--replace", ".claude/skills/commit"),
        ("--keep", ".claude/agents/a.md"),
    ]);

    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(out.stdout.is_empty(), "{}", text(&out));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("config"),
        "{}",
        text(&out)
    );
    assert_eq!(sandbox.snapshot(), before);
}

#[test]
fn a_path_that_is_not_a_conflict_is_refused() {
    let sandbox = with_personal_files();
    write(&sandbox.config.join(".agents.lock"), "");
    let before = sandbox.snapshot();

    for flags in [
        vec![("--replace", ".claude/settings.json")],
        vec![("--keep", "dotfiles/a.toml")],
        vec![
            ("--replace", ".claude/agents/a.md"),
            ("--keep", ".claude/agents/b.md"),
        ],
        vec![
            ("--replace", ".claude/agents/a.md"),
            ("--keep", ".claude/agents/a.md"),
        ],
    ] {
        let out = sandbox.resolve(&flags);
        assert_eq!(out.status.code(), Some(1), "{flags:?}\n{}", text(&out));
        assert!(out.stdout.is_empty(), "{}", text(&out));
        assert_eq!(sandbox.snapshot(), before, "{flags:?}");
    }
    let neither = sandbox.run(&["ai", "resolve", "--json"]);
    assert!(!neither.status.success(), "{}", text(&neither));
}

#[test]
fn a_kept_file_and_folder_stay_theirs_and_count_as_healthy() {
    let sandbox = with_personal_files();

    let out = sandbox.resolved(&[
        ("--keep", ".claude/agents/a.md"),
        ("--keep", ".claude/skills/commit"),
        ("--keep", ".agents/skills/commit"),
        ("--keep", ".codex/agents/a.toml"),
    ]);
    assert_eq!(out["installed"], true, "{out}");
    assert_eq!(out["conflicts"][1]["kept"], true);
    // Keeping it again is fine.
    sandbox.resolved(&[("--keep", ".claude/agents/a.md")]);

    let reinstall = sandbox.ok(&["ai", "reinstall"]);
    let startup = sandbox.ok(&["ai", "status"]);
    for out in [reinstall, startup] {
        assert!(
            !String::from_utf8_lossy(&out.stderr).contains("incomplete"),
            "{}",
            text(&out)
        );
    }
    assert_eq!(sandbox.read(".claude/agents/a.md"), "my a\n");
    assert_eq!(sandbox.read(".claude/skills/commit/notes.txt"), "notes\n");
    let status = sandbox.status();
    assert_eq!(linked(&status), providers([true; 4]), "{status}");
    assert_eq!(status["installed"], true);
    assert_eq!(status["conflicts"].as_array().unwrap().len(), 4);

    // Kept even once it matches Hyprlayer's bytes.
    sandbox.write(".claude/agents/a.md", "our a\n");
    sandbox.ok(&["ai", "reinstall"]);
    assert!(!sandbox.is_link_to_store(".claude/agents/a.md"));

    // Replacing a kept path drops it from the list.
    let replaced = sandbox.resolved(&[("--replace", ".claude/skills/commit")]);
    assert_eq!(replaced["conflicts"].as_array().unwrap().len(), 3);
    assert!(sandbox.is_link_to_store(".claude/skills/commit"));
}

#[test]
fn a_kept_path_whose_file_is_gone_is_dropped_and_linked() {
    let sandbox = with_personal_files();
    sandbox.resolved(&[
        ("--keep", ".claude/agents/a.md"),
        ("--keep", ".claude/skills/commit"),
    ]);

    fs::remove_file(sandbox.path(".claude/agents/a.md")).unwrap();
    sandbox.ok(&["ai", "status"]);

    assert!(sandbox.is_link_to_store(".claude/agents/a.md"));
    assert_eq!(
        sandbox.read_config()["agentsKept"],
        json!([sandbox.str(".claude/skills/commit")])
    );
    // A file that takes its place later is a new conflict.
    fs::remove_file(sandbox.path(".claude/agents/a.md")).unwrap();
    sandbox.write(".claude/agents/a.md", "mine again\n");
    let status = sandbox.status();
    assert_eq!(status["conflicts"][1]["kept"], false, "{status}");
}

#[test]
fn a_linked_folder_is_one_conflict_and_only_the_link_moves() {
    let sandbox = Sandbox::downloaded();
    sandbox.write("dotfiles/agents/a.md", "dotfiles a\n");
    fs::create_dir_all(sandbox.path(".claude")).unwrap();
    symlink(
        sandbox.path("dotfiles/agents"),
        sandbox.path(".claude/agents"),
    )
    .unwrap();

    let status = sandbox.status();
    assert_eq!(
        status["conflicts"],
        json!([conflict(
            sandbox.str(".claude/agents"),
            "claude",
            &["claude"],
            "link",
            false
        )])
    );
    {
        let _locked = sandbox.break_last_folder();
        let out = sandbox.resolve(&[("--replace", ".claude/agents")]);
        assert_eq!(out.status.code(), Some(1), "{}", text(&out));
        assert_eq!(
            fs::read_link(sandbox.path(".claude/agents")).unwrap(),
            sandbox.path("dotfiles/agents")
        );
    }

    let out = sandbox.resolved(&[("--replace", ".claude/agents")]);

    assert_eq!(out["conflicts"], json!([]), "{out}");
    assert_eq!(out["installed"], true);
    assert!(!sandbox.path(".claude/agents").is_symlink());
    assert!(sandbox.is_link_to_store(".claude/agents/b.md"));
    assert_eq!(
        fs::read_link(out["replaced"][0]["backup"].as_str().unwrap()).unwrap(),
        sandbox.path("dotfiles/agents")
    );
    assert_eq!(sandbox.read("dotfiles/agents/a.md"), "dotfiles a\n");
    assert_eq!(
        fs::read_dir(sandbox.path("dotfiles/agents"))
            .unwrap()
            .count(),
        1
    );
}

#[test]
fn a_kept_folder_link_into_the_store_stays_kept() {
    let sandbox = Sandbox::downloaded();
    let folder = sandbox.path(".agents/skills");
    fs::create_dir_all(folder.parent().unwrap()).unwrap();
    symlink(sandbox.store().join("claude/skills"), &folder).unwrap();

    let out = sandbox.resolved(&[("--keep", ".agents/skills")]);

    let kept = json!([conflict(
        sandbox.str(".agents/skills"),
        "codex",
        &["codex", "opencode", "antigravity"],
        "link",
        true
    )]);
    assert_eq!(out["conflicts"], kept);
    assert_eq!(out["installed"], true);
    sandbox.ok(&["ai", "status"]);
    sandbox.ok(&["ai", "reinstall"]);
    assert_eq!(sandbox.status()["conflicts"], kept);
    assert!(folder.is_symlink());
    assert_eq!(
        sandbox.read_config()["agentsKept"],
        json!([sandbox.str(".agents/skills")])
    );

    // Once it is a real folder, it is Hyprlayer's to fill again.
    fs::remove_file(&folder).unwrap();
    fs::create_dir(&folder).unwrap();
    sandbox.ok(&["ai", "status"]);
    assert_eq!(sandbox.status()["conflicts"], json!([]));
    assert!(sandbox.is_link_to_store(".agents/skills/commit"));
}

/// A file and a skill folder of theirs that can't be read, beside ones that can.
fn with_unreadable_files() -> (Sandbox, [Locked; 2]) {
    let sandbox = with_personal_files();
    sandbox.write(".claude/agents/b.md", "my b\n");
    sandbox.write(".claude/skills/code_review/SKILL.md", "my review\n");
    let locked = [".claude/agents/b.md", ".claude/skills/code_review"]
        .map(|path| Locked::unreadable(sandbox.path(path)));
    (sandbox, locked)
}

#[test]
fn an_unreadable_entry_is_a_conflict_and_hides_no_other() {
    let (sandbox, locked) = with_unreadable_files();

    let status = sandbox.status();

    let listed: Vec<_> = status["conflicts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["path"].as_str().unwrap(), c["kind"].as_str().unwrap()))
        .collect();
    let paths = [
        (sandbox.str(".agents/skills/commit"), "folder"),
        (sandbox.str(".claude/agents/a.md"), "file"),
        (sandbox.str(".claude/agents/b.md"), "file"),
        (sandbox.str(".claude/skills/code_review"), "folder"),
        (sandbox.str(".claude/skills/commit"), "folder"),
        (sandbox.str(".codex/agents/a.toml"), "link"),
    ];
    let paths: Vec<_> = paths.iter().map(|(p, kind)| (p.as_str(), *kind)).collect();
    assert_eq!(listed, paths);

    // The others can still be settled.
    let out = sandbox.resolved(&[
        ("--replace", ".claude/agents/a.md"),
        ("--keep", ".claude/skills/commit"),
    ]);
    assert_eq!(out["installed"], false, "{out}");
    assert!(sandbox.is_link_to_store(".claude/agents/a.md"));
    drop(locked);
    assert_eq!(sandbox.read(".claude/agents/b.md"), "my b\n");
    assert_eq!(
        sandbox.read(".claude/skills/code_review/SKILL.md"),
        "my review\n"
    );
}

#[test]
fn a_reinstall_stops_at_an_unreadable_entry_until_it_is_settled() {
    let (sandbox, locked) = with_unreadable_files();
    write(&sandbox.config.join(".agents.lock"), "");

    let out = sandbox.run(&["ai", "reinstall"]);

    assert!(!out.status.success(), "{}", text(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(&sandbox.str(".claude/skills/code_review")),
        "{stderr}"
    );
    assert!(stderr.contains("hyprlayer ai resolve"), "{stderr}");
    assert!(!sandbox.path(".codex/skills").exists());

    sandbox.resolved(&[
        ("--keep", ".agents/skills/commit"),
        ("--keep", ".claude/agents/a.md"),
        ("--keep", ".claude/agents/b.md"),
        ("--keep", ".claude/skills/code_review"),
        ("--keep", ".claude/skills/commit"),
        ("--keep", ".codex/agents/a.toml"),
    ]);
    sandbox.ok(&["ai", "reinstall"]);
    drop(locked);
    assert_eq!(sandbox.read(".claude/agents/b.md"), "my b\n");
}

#[test]
fn replacing_an_unreadable_entry_backs_it_up_or_changes_nothing() {
    let (sandbox, [file, folder]) = with_unreadable_files();
    write(&sandbox.config.join(".agents.lock"), "");

    // The folder can't be moved, so the file beside it isn't either.
    let refused = sandbox.resolve(&[
        ("--replace", ".claude/agents/b.md"),
        ("--replace", ".claude/skills/code_review"),
    ]);
    assert_eq!(refused.status.code(), Some(1), "{}", text(&refused));
    assert!(sandbox.backups().is_empty());
    assert!(!sandbox.path(".codex/skills").exists());

    let out = sandbox.resolved(&[("--replace", ".claude/agents/b.md")]);
    let backup = PathBuf::from(out["replaced"][0]["backup"].as_str().unwrap());
    fs::set_permissions(&backup, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(fs::read_to_string(backup).unwrap(), "my b\n");
    assert!(sandbox.is_link_to_store(".claude/agents/b.md"));
    std::mem::forget(file);
    drop(folder);
    assert_eq!(
        sandbox.read(".claude/skills/code_review/SKILL.md"),
        "my review\n"
    );
}

#[test]
fn an_unreadable_file_that_cannot_be_copied_to_another_drive_stays() {
    let (sandbox, locked) = with_unreadable_files();
    let drive = OtherDrive::new();
    let backups = drive.path.join("backups");
    fs::create_dir(&backups).unwrap();
    symlink(&backups, sandbox.config.join("agent-backups")).unwrap();

    let out = sandbox.resolve(&[("--replace", ".claude/agents/b.md")]);

    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("Failed to back up"), "{}", text(&out));
    assert_eq!(fs::read_dir(&backups).unwrap().count(), 0);
    drop(locked);
    assert_eq!(sandbox.read(".claude/agents/b.md"), "my b\n");
    assert!(!sandbox.path(".codex/skills").exists());
}

#[test]
fn a_hard_link_saved_by_rename_is_theirs_only_if_its_text_differs() {
    let sandbox = Sandbox::downloaded();
    sandbox.ok(&["ai", "reinstall"]);
    for (live, stored, saved) in [
        (".claude/agents/a.md", "claude/agents/a.md", "edited\n"),
        (".claude/agents/b.md", "claude/agents/b.md", "our b\n"),
    ] {
        fs::remove_file(sandbox.path(live)).unwrap();
        fs::hard_link(sandbox.store().join(stored), sandbox.path(live)).unwrap();
        // What an editor that writes a new file and renames it does.
        let temp = sandbox.path("saving");
        write(&temp, saved);
        fs::rename(temp, sandbox.path(live)).unwrap();
    }

    let status = sandbox.status();
    assert_eq!(
        status["conflicts"],
        json!([conflict(
            sandbox.str(".claude/agents/a.md"),
            "claude",
            &["claude"],
            "file",
            false
        )])
    );
    assert!(!sandbox.run(&["ai", "reinstall"]).status.success());

    assert_eq!(sandbox.read(".claude/agents/a.md"), "edited\n");
    assert!(!sandbox.path(".claude/agents/a.md").is_symlink());
    assert!(sandbox.is_link_to_store(".claude/agents/b.md"));
    assert_eq!(
        fs::read_to_string(sandbox.store().join("claude/agents/a.md")).unwrap(),
        "our a\n"
    );
}

/// A second filesystem, so that renaming into the backup folder fails.
struct OtherDrive {
    path: PathBuf,
    _dir: tempfile::TempDir,
}

impl OtherDrive {
    #[cfg(target_os = "macos")]
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("drive.dmg");
        let path = dir.path().join("mount");
        fs::create_dir(&path).unwrap();
        let hdiutil = |args: &[&str]| {
            let out = Command::new("hdiutil").args(args).output().unwrap();
            assert!(out.status.success(), "{}", text(&out));
        };
        let image = image.to_str().unwrap();
        hdiutil(&[
            "create", "-size", "4m", "-fs", "HFS+", "-volname", "other", image,
        ]);
        hdiutil(&[
            "attach",
            "-nobrowse",
            "-mountpoint",
            path.to_str().unwrap(),
            image,
        ]);
        Self { path, _dir: dir }
    }

    #[cfg(not(target_os = "macos"))]
    fn new() -> Self {
        let dir = tempfile::tempdir_in("/dev/shm").unwrap();
        Self {
            path: dir.path().to_path_buf(),
            _dir: dir,
        }
    }
}

impl Drop for OtherDrive {
    fn drop(&mut self) {
        if cfg!(target_os = "macos") {
            let _ = Command::new("hdiutil")
                .args(["detach", "-force"])
                .arg(&self.path)
                .output();
        }
    }
}

#[test]
fn a_backup_on_another_drive_is_copied_and_rolled_back() {
    use std::os::unix::fs::MetadataExt;
    let sandbox = with_personal_files();
    let drive = OtherDrive::new();
    assert_ne!(
        fs::metadata(&drive.path).unwrap().dev(),
        fs::metadata(&sandbox.home).unwrap().dev(),
        "the backup folder is on the same drive"
    );
    let backups = drive.path.join("backups");
    fs::create_dir(&backups).unwrap();
    symlink(&backups, sandbox.config.join("agent-backups")).unwrap();
    // A link and a mode inside their folder must survive the copy.
    let folder = sandbox.path(".claude/skills/commit");
    symlink("notes.txt", folder.join("latest")).unwrap();
    fs::set_permissions(folder.join("notes.txt"), fs::Permissions::from_mode(0o600)).unwrap();

    {
        write(&sandbox.config.join(".agents.lock"), "");
        let _locked = Locked::new(sandbox.config.clone());
        let before = sandbox.snapshot();
        let out = sandbox.resolve(&[("--replace", ".claude/skills/commit")]);
        assert_eq!(out.status.code(), Some(1), "{}", text(&out));
        assert_eq!(sandbox.snapshot(), before);
        assert_eq!(fs::read_dir(&backups).unwrap().count(), 0);
    }

    let out = sandbox.resolved(&[("--replace", ".claude/skills/commit")]);

    let backup = PathBuf::from(out["replaced"][0]["backup"].as_str().unwrap());
    assert_eq!(
        fs::read_to_string(backup.join("SKILL.md")).unwrap(),
        "my commit\n"
    );
    assert_eq!(
        fs::read_link(backup.join("latest")).unwrap(),
        Path::new("notes.txt")
    );
    let mode = fs::metadata(backup.join("notes.txt"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    assert!(sandbox.is_link_to_store(".claude/skills/commit"));
}

#[test]
#[ignore = "downloads the 1.6.5 bundle from GitHub"]
fn a_forced_reinstall_leaves_unsettled_and_kept_paths_alone() {
    // A published release, so a version bump doesn't break the test.
    let args = ["ai", "reinstall", "--force", "--version", "1.6.5"];
    let sandbox = Sandbox::configured();
    sandbox.write(".claude/agents/codebase-locator.md", "my locator\n");
    sandbox.write(".claude/skills/commit/SKILL.md", "my commit\n");
    // Our skill with an edited SKILL.md: every other file still matches our digests.
    let ours = Path::new(env!("CARGO_MANIFEST_DIR")).join("claude/skills/code_review/scripts");
    let script = fs::read_to_string(ours.join("run-codex.sh")).unwrap();
    let skill = ".claude/skills/code_review";
    sandbox.write(&format!("{skill}/SKILL.md"), "my review\n");
    sandbox.write(&format!("{skill}/SKILL.md.hyprlayer-backup"), "my copy\n");
    sandbox.write(&format!("{skill}/scripts/run-codex.sh"), &script);
    // Shipped by the recorded install, dropped by this one.
    sandbox.write(&format!("{skill}/scripts/dropped.sh"), "dropped\n");
    let record = json!({
        "version": "1.6.0",
        "harness": "claude",
        "min_cli_version": "1.6.0",
        "files": [{
            "path": "skills/code_review/scripts/dropped.sh",
            "sha256": hex::encode(Sha256::digest("dropped\n")),
        }],
    });
    sandbox.write(".claude/.hyprlayer-manifest.json", &record.to_string());
    let folder = || {
        let mut all = sandbox.snapshot();
        all.retain(|path, _| path.starts_with(sandbox.path(skill)));
        all
    };
    let before = folder();

    let first = sandbox.run(&args);
    // Not any failure: the download must have worked.
    assert!(
        String::from_utf8_lossy(&first.stderr).contains("incomplete"),
        "{}",
        text(&first)
    );
    assert_eq!(folder(), before);
    let kept = [
        ".claude/agents/codebase-locator.md",
        ".claude/skills/commit",
        skill,
    ]
    .map(|path| sandbox.str(path));
    let [locator, commit, review] = &kept;
    sandbox.ok(&[
        "ai",
        "resolve",
        "--version",
        "1.6.5",
        "--keep",
        locator,
        "--keep",
        commit,
        "--keep",
        review,
    ]);
    assert_eq!(sandbox.pin(), "1.6.5");

    // Our old installs' leftovers are swept, but never inside a kept folder.
    sandbox.write(
        ".claude/skills/commit/SKILL.md.hyprlayer-backup",
        "my copy\n",
    );

    sandbox.ok(&args);

    assert_eq!(
        sandbox.read(".claude/agents/codebase-locator.md"),
        "my locator\n"
    );
    assert_eq!(
        sandbox.read(".claude/skills/commit/SKILL.md"),
        "my commit\n"
    );
    assert_eq!(
        sandbox.read(".claude/skills/commit/SKILL.md.hyprlayer-backup"),
        "my copy\n"
    );
    assert_eq!(sandbox.status()["installed"], true);
}

/// What a failed command told the person.
fn refused(out: &Output) -> String {
    assert!(!out.status.success(), "{}", text(out));
    String::from_utf8_lossy(&out.stderr).into_owned()
}

const REPLACE: &str = "hyprlayer ai resolve --replace \"<path>\"";
const KEEP: &str = "hyprlayer ai resolve --keep \"<path>\"";

#[test]
fn following_the_advice_finishes_an_install_of_another_version() {
    let sandbox = Sandbox::with_conflicts_only_in_other();
    sandbox.ok(&["ai", "reinstall"]);

    // Printed the way the pin is saved, without the tag's "v".
    let advice = refused(&sandbox.run(&["ai", "reinstall", "--version", "v0.0.2"]));
    assert_eq!(sandbox.pin(), Value::Null);

    let before = sandbox.snapshot();
    let status = sandbox.follow(&advice, "hyprlayer ai status", "");
    let status = String::from_utf8_lossy(&status.stdout).into_owned();
    assert_eq!(sandbox.snapshot(), before, "looking must not undo it");
    for name in ["c.md", "d.md"] {
        let path = sandbox.str(&format!(".claude/agents/{name}"));
        assert!(status.contains(&path), "{status}");
    }

    let first = sandbox.follow(&status, REPLACE, ".claude/agents/c.md");
    assert!(
        text(&first).contains("1 conflicts left"),
        "{}",
        text(&first)
    );
    assert_eq!(sandbox.read(".claude/agents/c.md"), "other c\n");
    assert_eq!(sandbox.pin(), Value::Null, "one conflict is still open");
    assert_eq!(sandbox.read_config()["agentsInstalledVersion"], VERSION);

    sandbox.follow(&advice, KEEP, ".claude/agents/d.md");

    assert_eq!(sandbox.pin(), OTHER);
    let status = sandbox.json(&["ai", "status", "--json"]);
    assert_eq!(status["installed"], true, "{status}");
    assert_eq!(status["assetsVersion"], OTHER);
    assert_eq!(sandbox.read(".claude/agents/a.md"), "other a\n");
    assert_eq!(sandbox.read(".claude/agents/c.md"), "other c\n");
    assert_eq!(sandbox.read(".claude/agents/d.md"), "my d\n");
}

#[test]
fn a_shared_path_is_linked_to_the_version_asked_for() {
    let sandbox = Sandbox::with_conflicts_only_in_other();
    for name in ["c.md", "d.md"] {
        fs::remove_file(sandbox.path(".claude/agents").join(name)).unwrap();
    }
    sandbox.write(".claude/agents/a.md", "my a\n");

    let advice = refused(&sandbox.run(&["ai", "reinstall", "--version", OTHER]));
    sandbox.follow(&advice, REPLACE, ".claude/agents/a.md");

    assert_eq!(sandbox.read(".claude/agents/a.md"), "other a\n");
    assert_eq!(sandbox.pin(), OTHER);
}

#[test]
fn following_the_advice_finishes_an_unpin() {
    let sandbox = Sandbox::with_conflicts_only_in_other();
    let mut config = sandbox.read_config();
    config["agentsPinnedVersion"] = json!(OTHER);
    sandbox.write_config(config);
    for name in ["c.md", "d.md"] {
        fs::remove_file(sandbox.path(".claude/agents").join(name)).unwrap();
    }
    sandbox.ok(&["ai", "reinstall"]);
    // Shipped by this binary's version only.
    sandbox.write(".claude/agents/b.md", "my b\n");
    sandbox.write(".claude/skills/code_review/SKILL.md", "my review\n");

    let advice = refused(&sandbox.run(&["ai", "reinstall", "--unpin"]));
    assert_eq!(sandbox.pin(), OTHER);
    let status = sandbox.follow(&advice, "hyprlayer ai status", "");
    let status = String::from_utf8_lossy(&status.stdout).into_owned();
    assert!(
        status.contains(&sandbox.str(".claude/agents/b.md")),
        "{status}"
    );

    sandbox.follow(&status, REPLACE, ".claude/agents/b.md");
    assert_eq!(sandbox.pin(), OTHER, "one conflict is still open");
    sandbox.follow(&advice, KEEP, ".claude/skills/code_review");

    assert_eq!(sandbox.pin(), Value::Null);
    assert_eq!(sandbox.read_config()["agentsInstalledVersion"], VERSION);
    let status = sandbox.json(&["ai", "status", "--json"]);
    assert_eq!(status["installed"], true, "{status}");
    assert_eq!(sandbox.read(".claude/agents/b.md"), "our b\n");
}

#[test]
fn a_startup_check_between_the_steps_loses_nothing() {
    let sandbox = Sandbox::with_conflicts_only_in_other();
    sandbox.ok(&["ai", "reinstall"]);
    let version = ["--version", OTHER];
    let resolve = |flag: &str, path: &str| {
        let path = sandbox.str(path);
        sandbox.ok(&[&["ai", "resolve", flag, path.as_str()][..], &version].concat());
    };
    // Any ordinary command puts the saved version back.
    let startup = || {
        sandbox.ok(&["ai", "status"]);
        assert_eq!(sandbox.pin(), Value::Null);
        assert_eq!(sandbox.read(".claude/agents/a.md"), "our a\n");
        assert_eq!(sandbox.status()["installed"], true);
    };

    refused(&sandbox.run(&["ai", "reinstall", "--version", OTHER]));
    startup();
    resolve("--replace", ".claude/agents/c.md");
    startup();
    resolve("--keep", ".claude/agents/d.md");

    assert_eq!(sandbox.pin(), OTHER);
    sandbox.ok(&["ai", "status"]);
    assert_eq!(sandbox.status()["installed"], true);
    assert_eq!(sandbox.read(".claude/agents/c.md"), "other c\n");
    assert_eq!(sandbox.read(".claude/agents/d.md"), "my d\n");
    let [backup] = &sandbox.backups()[..] else {
        panic!("{:?}", sandbox.backups());
    };
    let saved = fs::read_to_string(backup.join(".claude/agents/c.md")).unwrap();
    assert_eq!(saved, "my c\n");
}

#[test]
fn a_failed_resolve_of_another_version_leaves_no_pin() {
    let sandbox = Sandbox::with_conflicts_only_in_other();
    let paths = ["c.md", "d.md"].map(|name| sandbox.str(&format!(".claude/agents/{name}")));
    let _locked = sandbox.break_last_folder();
    let config = sandbox.read_config();

    let out = sandbox.run(&[
        "ai",
        "resolve",
        "--version",
        OTHER,
        "--replace",
        &paths[0],
        "--keep",
        &paths[1],
    ]);

    assert!(refused(&out).contains(".codex/skills"), "{}", text(&out));
    assert_eq!(sandbox.read_config(), config);
    assert_eq!(sandbox.read(".claude/agents/c.md"), "my c\n");
}

#[test]
fn json_for_another_version_still_reports_the_saved_pin() {
    let sandbox = Sandbox::with_conflicts_only_in_other();
    sandbox.ok(&["ai", "reinstall"]);
    let plain = sandbox.status();

    let asked = sandbox.json(&["ai", "status", "--json", "--version", OTHER]);

    assert_eq!(plain["conflicts"], json!([]));
    assert_eq!(asked["conflicts"].as_array().unwrap().len(), 2, "{asked}");
    assert_eq!(asked["desiredVersion"], OTHER);
    assert_eq!(asked["installed"], false);
    assert_eq!(asked["pinnedVersion"], Value::Null);
    assert_eq!(asked["assetsVersion"], VERSION);
    let keys = |value: &Value| {
        value
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(keys(&plain), keys(&asked));
}

#[test]
fn a_version_that_is_not_downloaded_says_how_to_get_it() {
    let sandbox = Sandbox::downloaded();
    let path = sandbox.str(".claude/agents/a.md");
    for args in [
        &["ai", "status", "--version", "0.0.9"][..],
        &["ai", "resolve", "--version", "0.0.9", "--keep", &path],
    ] {
        let error = refused(&sandbox.run(args));
        let command = "hyprlayer ai reinstall --version 0.0.9";
        assert!(commands(&error).any(|line| line == command), "{error}");
    }
}

#[test]
fn advice_for_another_config_file_names_it() {
    let sandbox = Sandbox::with_conflicts_only_in_other();
    fs::rename(
        sandbox.config.join("config.json"),
        sandbox.path("mine.json"),
    )
    .unwrap();
    let file = sandbox.str("mine.json");

    let args = [
        "ai",
        "reinstall",
        "--version",
        OTHER,
        "--config-file",
        &file,
    ];
    let advice = refused(&sandbox.run(&args));

    let flags = format!("--version {OTHER} --config-file \"{file}\"");
    for start in [
        "hyprlayer ai status".to_string(),
        REPLACE.to_string(),
        KEEP.to_string(),
    ] {
        let command = format!("{start} {flags}");
        assert!(commands(&advice).any(|line| line == command), "{advice}");
    }
}

#[test]
fn an_unreadable_entry_in_another_version_can_be_settled() {
    let sandbox = Sandbox::with_conflicts_only_in_other();
    fs::remove_file(sandbox.path(".claude/agents/d.md")).unwrap();
    let _locked = Locked::unreadable(sandbox.path(".claude/agents/c.md"));

    let advice = refused(&sandbox.run(&["ai", "reinstall", "--version", OTHER]));
    assert!(advice.contains("No agent files were changed"), "{advice}");
    sandbox.follow(&advice, KEEP, ".claude/agents/c.md");

    assert_eq!(sandbox.pin(), OTHER);
    assert_eq!(sandbox.status()["installed"], true);
}

#[test]
#[ignore = "downloads the 1.6.5 bundle from GitHub"]
fn an_unreadable_entry_met_by_a_download_can_be_settled() {
    let sandbox = Sandbox::configured();
    let path = ".claude/agents/codebase-locator.md";
    sandbox.write(path, "my locator\n");
    let _locked = Locked::unreadable(sandbox.path(path));

    let advice = refused(&sandbox.run(&["ai", "reinstall", "--version", "1.6.5"]));
    assert!(advice.contains("No agent files were changed"), "{advice}");
    sandbox.follow(&advice, KEEP, path);

    assert_eq!(sandbox.pin(), "1.6.5");
    assert_eq!(sandbox.status()["installed"], true);
}

/// Every entry of the store, so that damage to it shows.
fn stored(sandbox: &Sandbox) -> BTreeMap<PathBuf, String> {
    let mut all = sandbox.snapshot();
    all.retain(|path, _| path.starts_with(sandbox.store()));
    all
}

#[test]
fn a_folder_inside_the_store_is_a_conflict_and_the_store_stays_whole() {
    let shared: &[&str] = &["codex", "opencode", "antigravity"];
    for (link, harness, provider, affects, live) in [
        (
            ".agents",
            "claude",
            "codex",
            shared,
            ".agents/skills/commit",
        ),
        // Holds no `skills` folder, and must not be given one.
        (
            ".codex",
            "codex",
            "codex",
            &["codex"],
            ".codex/skills/commit",
        ),
        (
            ".claude",
            "claude",
            "claude",
            &["claude", "opencode"],
            ".claude/skills/commit",
        ),
    ] {
        let sandbox = Sandbox::downloaded();
        sandbox.link_into_store(link, harness);
        let before = stored(&sandbox);
        let listed = |kept| json!([conflict(sandbox.str(link), provider, affects, "link", kept)]);

        refused(&sandbox.run(&["ai", "reinstall"]));
        sandbox.ok(&["ai", "status"]);
        assert_eq!(stored(&sandbox), before, "{link}");
        let status = sandbox.status();
        assert_eq!(status["conflicts"], listed(false));
        assert_eq!(status["installed"], false);

        let kept = sandbox.resolved(&[("--keep", link)]);
        assert_eq!(kept["installed"], true, "{kept}");
        sandbox.ok(&["ai", "reinstall"]);
        sandbox.ok(&["ai", "status"]);
        assert_eq!(sandbox.status()["conflicts"], listed(true));
        assert_eq!(stored(&sandbox), before, "{link}");

        let out = sandbox.resolved(&[("--replace", link)]);
        assert_eq!(out["installed"], true, "{out}");
        assert_eq!(out["conflicts"], json!([]));
        assert!(!sandbox.path(link).is_symlink());
        assert!(sandbox.is_link_to_store(live));
        assert_eq!(stored(&sandbox), before, "{link}");
        assert_eq!(
            fs::read_link(out["replaced"][0]["backup"].as_str().unwrap()).unwrap(),
            sandbox.store().join(harness)
        );
    }
}

#[test]
#[cfg(debug_assertions)]
fn a_forced_download_leaves_a_folder_inside_the_store_alone() {
    for (link, harness) in [
        (".agents", "claude"),
        (".codex", "codex"),
        (".claude", "claude"),
    ] {
        let sandbox = Sandbox::downloaded();
        let port = publish(VERSION, &sandbox.store()).to_string();
        let force = || {
            let env = [("HYPRLAYER_TEST_GITHUB_PORT", port.as_str())];
            refused(&sandbox.run_with(&env, &["ai", "reinstall", "--force"]))
        };
        sandbox.link_into_store(link, harness);
        let bodies = || -> BTreeMap<PathBuf, String> {
            let all = stored(&sandbox).into_iter();
            all.map(|(path, value)| match value.starts_with("file") {
                true => (path.clone(), fs::read_to_string(&path).unwrap()),
                false => (path, value),
            })
            .collect()
        };
        let before = bodies();

        for _ in 0..2 {
            let error = force();
            assert!(error.contains("incomplete"), "{link}: {error}");
            assert_eq!(bodies(), before, "{link}");
        }
    }
}

#[test]
#[cfg(debug_assertions)]
fn following_the_advice_settles_a_folder_linked_to_an_edited_version() {
    let sandbox = Sandbox::downloaded();
    let port = publish(VERSION, &sandbox.store()).to_string();
    let run = |args: &[&str]| sandbox.run_with(&[("HYPRLAYER_TEST_GITHUB_PORT", &port)], args);
    sandbox.link_into_store(".agents/skills", "claude/skills");
    refused(&run(&["ai", "reinstall"]));
    sandbox.write(".agents/skills/commit/SKILL.md", "mine\n");

    let status = sandbox.ok(&["ai", "status", "--read-only"]);
    let path = sandbox.str(".agents/skills");
    let resolve = refused(&run(&["ai", "resolve", "--replace", &path]));
    for out in [&text(&status), &resolve] {
        let command = "hyprlayer ai reinstall";
        assert!(commands(out).any(|line| line == command), "{out}");
    }

    let advice = refused(&run(&["ai", "reinstall"]));
    assert!(advice.contains("agent-backups"), "{advice}");
    sandbox.follow(&advice, REPLACE, ".agents/skills");
    assert_eq!(sandbox.status()["installed"], true);
    assert_eq!(sandbox.read(".agents/skills/commit/SKILL.md"), "commit\n");
}

#[test]
#[cfg(debug_assertions)]
fn an_edited_version_and_an_unreadable_file_are_settled_by_the_advice() {
    let sandbox = Sandbox::downloaded();
    let port = publish(VERSION, &sandbox.store()).to_string();
    let run = |args: &[&str]| sandbox.run_with(&[("HYPRLAYER_TEST_GITHUB_PORT", &port)], args);
    sandbox.ok(&["ai", "reinstall"]);
    sandbox.write(".claude/agents/a.md", "edited\n");
    fs::remove_file(sandbox.path(".claude/agents/b.md")).unwrap();
    sandbox.write(".claude/agents/b.md", "my b\n");
    let locked = Locked::unreadable(sandbox.path(".claude/agents/b.md"));

    let advice = refused(&run(&["ai", "reinstall"]));
    assert!(!advice.contains("ai resolve"), "a dead end: {advice}");
    let command = "hyprlayer ai reinstall";
    assert!(commands(&advice).any(|line| line == command), "{advice}");

    drop(locked);
    let advice = refused(&run(&["ai", "reinstall"]));
    sandbox.follow(&advice, KEEP, ".claude/agents/b.md");
    assert_eq!(sandbox.status()["installed"], true);
    assert_eq!(sandbox.read(".claude/agents/b.md"), "my b\n");
}

#[test]
fn one_skill_reached_by_two_names_is_one_conflict() {
    for (flag, name) in [
        ("--replace", ".claude/skills/commit"),
        ("--replace", ".agents/skills/commit"),
        ("--keep", ".claude/skills/commit"),
        ("--keep", ".agents/skills/commit"),
    ] {
        let sandbox = Sandbox::downloaded();
        sandbox.write(".claude/skills/commit/SKILL.md", "my commit\n");
        symlink(sandbox.path(".claude"), sandbox.path(".agents")).unwrap();
        let listed = |kept| {
            json!([conflict(
                sandbox.str(".claude/skills/commit"),
                "claude",
                &["claude", "codex", "opencode", "antigravity"],
                "folder",
                kept
            )])
        };
        assert_eq!(sandbox.status()["conflicts"], listed(false));

        let out = sandbox.resolved(&[(flag, name)]);

        assert_eq!(out["installed"], true, "{flag} {name}: {out}");
        if flag == "--replace" {
            assert_eq!(out["conflicts"], json!([]));
            let backup = Path::new(out["replaced"][0]["backup"].as_str().unwrap());
            let saved = fs::read_to_string(backup.join("SKILL.md")).unwrap();
            assert_eq!(saved, "my commit\n");
        } else {
            assert_eq!(out["conflicts"], listed(true));
            sandbox.ok(&["ai", "reinstall"]);
            assert_eq!(
                sandbox.read(".claude/skills/commit/SKILL.md"),
                "my commit\n"
            );
        }
    }
}

#[test]
fn both_names_of_one_skill_can_be_replaced_in_one_call() {
    let sandbox = Sandbox::downloaded();
    sandbox.write(".claude/skills/commit/SKILL.md", "my commit\n");
    symlink(sandbox.path(".claude"), sandbox.path(".agents")).unwrap();

    let out = sandbox.resolved(&[
        ("--replace", ".agents/skills/commit"),
        ("--replace", ".claude/skills/commit"),
    ]);

    assert_eq!(out["installed"], true, "{out}");
    assert_eq!(out["replaced"].as_array().unwrap().len(), 1, "{out}");
}

#[test]
fn both_names_of_one_skill_kept_by_an_older_version_stay_kept() {
    let sandbox = Sandbox::downloaded();
    sandbox.write(".claude/skills/commit/SKILL.md", "my commit\n");
    symlink(sandbox.path(".claude"), sandbox.path(".agents")).unwrap();
    let mut config = sandbox.read_config();
    config["agentsKept"] = json!([
        sandbox.str(".agents/skills/commit"),
        sandbox.str(".claude/skills/commit")
    ]);
    sandbox.write_config(config);

    sandbox.ok(&["ai", "reinstall"]);

    assert_eq!(sandbox.status()["installed"], true);
    assert_eq!(
        sandbox.read(".claude/skills/commit/SKILL.md"),
        "my commit\n"
    );
}

#[test]
fn status_for_another_config_file_prints_commands_that_change_that_one() {
    let sandbox = with_personal_files();
    let theirs = sandbox.path("mine.json");
    fs::copy(sandbox.config.join("config.json"), &theirs).unwrap();
    let file = sandbox.str("mine.json");
    let args = ["ai", "status", "--read-only", "--config-file", &file];
    let before = sandbox.read_config();

    let status = text(&sandbox.ok(&args));
    sandbox.follow(&status, KEEP, ".claude/agents/a.md");

    assert_eq!(sandbox.read_config(), before);
    let saved: Value = serde_json::from_str(&sandbox.read("mine.json")).unwrap();
    assert_eq!(
        saved["agentsKept"],
        json!([sandbox.str(".claude/agents/a.md")])
    );
}

#[test]
fn a_failed_resolve_leaves_an_old_config_as_it_was() {
    let sandbox = with_personal_files();
    sandbox.write_config(json!({ "version": 3, "disableUpdateCheck": true }));
    write(&sandbox.config.join(".agents.lock"), "");
    let before = sandbox.snapshot();

    let path = sandbox.str(".claude/settings.json");
    refused(&sandbox.run(&["ai", "resolve", "--replace", &path]));

    assert_eq!(sandbox.snapshot(), before);
}

#[test]
fn startup_warns_once_about_a_file_it_cannot_read() {
    let (sandbox, _locked) = with_unreadable_files();

    let out = sandbox.ok(&["ai", "status"]);

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr.matches("can't tell whether").count(), 1, "{stderr}");
    assert!(!stderr.contains("Nothing was changed"), "{stderr}");
    assert!(sandbox.read_config()["lastAgentCheck"].is_i64());
    refused(&sandbox.run(&["ai", "reinstall"]));
}

#[test]
#[cfg(debug_assertions)]
fn hyprlayers_own_hook_does_not_count_as_a_change_to_settings() {
    let sandbox = Sandbox::configured();
    sandbox.write_config(json!({
        "version": 4,
        "disableUpdateCheck": true,
        "telemetry": {
            "mode": "anonymous",
            "installationId": "11111111-2222-3333-4444-555555555555",
            "deviceSalt": "deadbeefdeadbeefdeadbeefdeadbeef",
            "lastEnrollmentCheck": 9_999_999_999u64
        }
    }));
    sandbox.bundle(
        "claude",
        &[
            ("agents/a.md", "our a\n"),
            ("settings.json", r#"{"env": {"A": "1"}}"#),
            ("skills/commit/SKILL.md", "commit\n"),
        ],
    );
    sandbox.bundle("codex", &[("agents/a.toml", "name = \"our a\"\n")]);
    let port = publish(VERSION, &sandbox.store()).to_string();
    let force = || {
        let env = [("HYPRLAYER_TEST_GITHUB_PORT", port.as_str())];
        let out = sandbox.run_with(&env, &["ai", "reinstall", "--force"]);
        assert!(out.status.success(), "{}", text(&out));
        text(&out)
    };

    force();
    let settings = sandbox.read(".claude/settings.json");
    assert!(settings.contains("record-from-hook"), "{settings}");
    let again = force();
    assert!(!again.contains("settings.json"), "{again}");
    assert_eq!(sandbox.read(".claude/settings.json"), settings);

    let mine = settings.replace("\"1\"", "\"2\"");
    sandbox.write(".claude/settings.json", &mine);
    let kept = force();
    assert!(kept.contains("Kept your modified settings.json"), "{kept}");
    assert_eq!(sandbox.read(".claude/settings.json"), mine);
}

/// A version that ships `settings.json`, with telemetry on.
fn recording() -> Sandbox {
    let sandbox = Sandbox::downloaded();
    sandbox.write_config(json!({
        "version": 4,
        "disableUpdateCheck": true,
        "telemetry": {
            "mode": "anonymous",
            "installationId": "11111111-2222-3333-4444-555555555555",
            "deviceSalt": "deadbeefdeadbeefdeadbeefdeadbeef",
            "lastEnrollmentCheck": 9_999_999_999u64
        }
    }));
    sandbox.bundle(
        "claude",
        &[
            ("agents/a.md", "our a\n"),
            ("settings.json", "{}\n"),
            ("skills/commit/SKILL.md", "commit\n"),
        ],
    );
    sandbox
}

const HOOK_SKIPPED: &str = "Stop hook was not changed";

/// Runs every command that writes the hook, and checks the store and who is told.
fn hook_commands_leave_the_store_alone(sandbox: &Sandbox, before: &BTreeMap<PathBuf, String>) {
    for (args, told) in [
        (&["ai", "status"][..], false),
        (&["ai", "reinstall"], false),
        (&["telemetry", "on"], true),
        (&["telemetry", "hook", "install"], true),
        (&["telemetry", "off"], false),
        (&["telemetry", "hook", "uninstall"], false),
    ] {
        let out = sandbox.run(args);
        let said = text(&out).matches(HOOK_SKIPPED).count();
        assert_eq!(said, usize::from(told), "{args:?}\n{}", text(&out));
        assert_eq!(&stored(sandbox), before, "{args:?}");
        assert_eq!(sandbox.status()["installed"], true, "{args:?}");
    }
}

#[test]
fn keeping_a_claude_folder_inside_the_store_never_puts_the_hook_there() {
    for through_another_link in [false, true] {
        let sandbox = recording();
        if through_another_link {
            sandbox.link_into_store("dotfiles", "");
            symlink(sandbox.path("dotfiles/claude"), sandbox.path(".claude")).unwrap();
        } else {
            sandbox.link_into_store(".claude", "claude");
        }
        let before = stored(&sandbox);

        let kept = sandbox.resolve(&[("--keep", ".claude")]);

        assert!(kept.status.success(), "{}", text(&kept));
        assert!(!text(&kept).contains(HOOK_SKIPPED), "{}", text(&kept));
        assert_eq!(stored(&sandbox), before);
        hook_commands_leave_the_store_alone(&sandbox, &before);
        let again = sandbox.resolved(&[("--keep", ".claude")]);
        assert_eq!(again["installed"], true, "{again}");
        assert_eq!(stored(&sandbox), before);
    }
}

#[test]
fn a_settings_file_linked_into_the_store_stays_a_link_without_the_hook() {
    let sandbox = recording();
    sandbox.link_into_store(".claude/settings.json", "claude/settings.json");
    let before = stored(&sandbox);

    sandbox.ok(&["ai", "reinstall"]);

    assert_eq!(stored(&sandbox), before);
    hook_commands_leave_the_store_alone(&sandbox, &before);
    assert!(sandbox.is_link_to_store(".claude/settings.json"));
}

#[test]
fn a_stored_settings_link_that_leads_elsewhere_is_not_replaced() {
    let sandbox = recording();
    let shipped = sandbox.store().join("claude/settings.json");
    sandbox.write("mine.json", "{}\n");
    fs::remove_file(&shipped).unwrap();
    symlink(sandbox.path("mine.json"), &shipped).unwrap();
    sandbox.link_into_store(".claude", "claude");
    let before = stored(&sandbox);

    let out = refused(&sandbox.run(&["telemetry", "hook", "install"]));

    assert!(out.contains(HOOK_SKIPPED), "{out}");
    assert_eq!(stored(&sandbox), before);
}

#[test]
fn removing_the_hook_never_rewrites_the_store() {
    let sandbox = recording();
    let hook = r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"hyprlayer telemetry record-from-hook"}]}]}}"#;
    sandbox.bundle("claude", &[("settings.json", hook)]);
    sandbox.link_into_store(".claude", "claude");
    let settings = || fs::read_to_string(sandbox.store().join("claude/settings.json")).unwrap();

    sandbox.run(&["telemetry", "off"]);
    assert_eq!(settings(), hook);
    let out = refused(&sandbox.run(&["telemetry", "hook", "uninstall"]));

    assert!(out.contains(HOOK_SKIPPED), "{out}");
    assert_eq!(settings(), hook);
}

#[test]
fn a_claude_folder_linked_to_dotfiles_still_gets_the_hook() {
    let sandbox = recording();
    fs::create_dir_all(sandbox.path("dotfiles/claude")).unwrap();
    symlink(sandbox.path("dotfiles/claude"), sandbox.path(".claude")).unwrap();

    sandbox.ok(&["ai", "reinstall"]);

    let settings = sandbox.read("dotfiles/claude/settings.json");
    assert!(settings.contains("record-from-hook"), "{settings}");
}
