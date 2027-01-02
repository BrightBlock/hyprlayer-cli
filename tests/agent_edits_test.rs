//! Edits made in an installed agent file reach the store, and survive every path that drops them.

#![cfg(unix)]

mod common;
use common::*;

use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const OLD: &str = "0.0.1";

#[derive(Clone, Copy, Debug)]
enum Kind {
    Symlink,
    HardLink,
}

struct Sandbox {
    _dir: tempfile::TempDir,
    home: PathBuf,
    config: PathBuf,
}

impl Sandbox {
    /// Links on an older version, with this binary's version already downloaded.
    fn on_an_old_version(kind: Kind) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let config = if cfg!(target_os = "macos") {
            home.join("Library/Application Support/hyprlayer")
        } else {
            home.join("hyprlayer")
        };
        let sandbox = Self {
            _dir: dir,
            home,
            config,
        };
        let settings = serde_json::json!({
            "version": 4,
            "disableUpdateCheck": true,
            "telemetry": { "mode": "off", "installationId": "deadbeef-dead-beef-dead-beefdeadbeef" }
        });
        write(&sandbox.config.join("config.json"), &settings.to_string());
        sandbox.bundle(
            OLD,
            "claude",
            &[
                ("agents/a.md", "old a\n"),
                ("agents/gone.md", "old gone\n"),
                ("skills/review/SKILL.md", "old review\n"),
                ("skills/review/run.sh", "old run\n"),
            ],
        );
        sandbox.bundle(OLD, "codex", &[("agents/a.toml", "name = \"old\"\n")]);
        sandbox.bundle(
            VERSION,
            "claude",
            &[
                ("agents/a.md", "new a\n"),
                ("skills/review/SKILL.md", "new review\n"),
                ("skills/review/run.sh", "new run\n"),
            ],
        );
        sandbox.bundle(VERSION, "codex", &[("agents/a.toml", "name = \"new\"\n")]);
        for (live, stored) in [
            (".claude/agents/a.md", "claude/agents/a.md"),
            (".claude/agents/gone.md", "claude/agents/gone.md"),
            (".codex/agents/a.toml", "codex/agents/a.toml"),
        ] {
            let (stored, live) = (sandbox.store(OLD).join(stored), sandbox.path(live));
            fs::create_dir_all(live.parent().unwrap()).unwrap();
            match kind {
                Kind::Symlink => symlink(stored, live).unwrap(),
                Kind::HardLink => fs::hard_link(stored, live).unwrap(),
            }
        }
        // Folders are links either way: junctions on Windows.
        for farm in [".claude/skills", ".agents/skills", ".codex/skills"] {
            fs::create_dir_all(sandbox.path(farm)).unwrap();
            symlink(
                sandbox.store(OLD).join("claude/skills/review"),
                sandbox.path(farm).join("review"),
            )
            .unwrap();
        }
        sandbox
    }

    fn bundle(&self, version: &str, harness: &str, files: &[(&str, &str)]) {
        let root = self.store(version).join(harness);
        let listed: Vec<_> = files
            .iter()
            .map(|(relative, body)| {
                write(&root.join(relative), body);
                serde_json::json!({ "path": relative, "sha256": hex::encode(Sha256::digest(body)) })
            })
            .collect();
        let manifest = serde_json::json!({
            "version": version,
            "harness": harness,
            "min_cli_version": "1.6.0",
            "files": listed,
        });
        write(&root.join("manifest.json"), &manifest.to_string());
    }

    fn store(&self, version: &str) -> PathBuf {
        self.config.join("agents").join(version)
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.home.join(relative)
    }

    /// What an editor that writes into the same file does.
    fn edit(&self, live: &str, body: &str) {
        fs::write(self.path(live), body).unwrap();
    }

    fn read(&self, live: &str) -> String {
        fs::read_to_string(self.path(live)).unwrap()
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_under(&[], args)
    }

    fn run_under(&self, wrapper: &[&str], args: &[&str]) -> Output {
        self.run_with(&[], wrapper, args)
    }

    fn run_with(&self, env: &[(&str, &str)], wrapper: &[&str], args: &[&str]) -> Output {
        let line = [wrapper, &[hyprlayer_bin()], args].concat();
        let mut cmd = Command::new(line[0]);
        isolate(&mut cmd, &self.home)
            .envs(env.iter().copied())
            .current_dir(&self.home)
            .args(&line[1..])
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

    /// Everything but the config, which any command may stamp.
    fn state(&self) -> BTreeMap<String, String> {
        let mut all = files(&self.home);
        for name in ["config.json", ".config.json.lock"] {
            all.retain(|path, _| !path.ends_with(&format!("hyprlayer/{name}")));
        }
        all
    }

    fn backups(&self) -> PathBuf {
        self.config.join("agent-backups")
    }

    /// Every saved file, keyed by its path below the one backup folder.
    fn saved(&self) -> BTreeMap<String, String> {
        let folders: Vec<_> = fs::read_dir(self.backups())
            .map(|entries| entries.map(|e| e.unwrap().path()).collect())
            .unwrap_or_default();
        assert!(folders.len() < 2, "{folders:?}");
        folders.first().map(|dir| files(dir)).unwrap_or_default()
    }
}

/// Files and links below `root`, by relative path.
fn files(root: &Path) -> BTreeMap<String, String> {
    fn visit(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let key = path.strip_prefix(root).unwrap().display().to_string();
            if path.is_symlink() {
                let target = fs::read_link(&path).unwrap();
                out.insert(key, format!("link {}", target.display()));
            } else if path.is_dir() {
                visit(root, &path, out);
            } else {
                out.insert(key, fs::read_to_string(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    visit(root, root, &mut out);
    out
}

fn expect(saved: &[(&str, &str)]) -> BTreeMap<String, String> {
    saved
        .iter()
        .map(|(path, body)| (path.to_string(), body.to_string()))
        .collect()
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

fn saved_lines(out: &Output) -> Vec<String> {
    String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter(|line| line.contains("agent-backups"))
        .map(str::to_string)
        .collect()
}

#[test]
fn an_upgrade_saves_edits_made_through_either_kind_of_link() {
    for kind in [Kind::Symlink, Kind::HardLink] {
        let sandbox = Sandbox::on_an_old_version(kind);
        sandbox.edit(".claude/agents/a.md", "my a\n");
        sandbox.edit(".claude/agents/gone.md", "my gone\n");
        sandbox.edit(".codex/agents/a.toml", "name = \"mine\"\n");
        sandbox.edit(".claude/skills/review/SKILL.md", "my review\n");
        sandbox.edit(".agents/skills/review/notes.txt", "my notes\n");
        // OS litter is nobody's edit.
        sandbox.edit(".claude/skills/review/.DS_Store", "finder\n");
        write(&sandbox.path("dotfiles/tips/t.md"), "tips\n");
        symlink(
            sandbox.path("dotfiles/tips"),
            sandbox.path(".codex/skills/review/tips"),
        )
        .unwrap();

        let out = sandbox.ok(&["ai", "reinstall"]);

        assert_eq!(
            sandbox.saved(),
            expect(&[
                (".claude/agents/a.md", "my a\n"),
                (".claude/agents/gone.md", "my gone\n"),
                (".codex/agents/a.toml", "name = \"mine\"\n"),
                (".claude/skills/review/SKILL.md", "my review\n"),
                (".claude/skills/review/notes.txt", "my notes\n"),
                (
                    ".claude/skills/review/tips",
                    &format!("link {}", sandbox.path("dotfiles/tips").display())
                ),
            ]),
            "{kind:?}\n{}",
            text(&out)
        );
        assert_eq!(sandbox.read(".claude/agents/a.md"), "new a\n");
        assert_eq!(
            sandbox.read(".claude/skills/review/SKILL.md"),
            "new review\n"
        );
        assert!(!sandbox.path(".claude/agents/gone.md").exists());
        let lines = saved_lines(&out);
        assert_eq!(lines.len(), 1, "{}", text(&out));
        assert!(lines[0].contains("Saved 6 edited"), "{lines:?}");
        assert!(lines[0].contains("with a new name"), "{lines:?}");

        let again = sandbox.ok(&["ai", "reinstall"]);
        assert!(saved_lines(&again).is_empty(), "{}", text(&again));
        assert_eq!(sandbox.saved().len(), 6);
    }
}

#[test]
fn an_edit_reached_through_two_links_is_saved_once() {
    let sandbox = Sandbox::on_an_old_version(Kind::Symlink);
    sandbox.bundle(
        OLD,
        "claude",
        &[
            ("agents/a.md", "old a\n"),
            ("agents/gone.md", "old gone\n"),
            ("skills/review/SKILL.md", "old review\n"),
            ("skills/review/run.sh", "old run\n"),
            ("skills/review/refs/guide.md", "old guide\n"),
        ],
    );
    // Their own shortcut into the installed skill.
    symlink(
        sandbox.store(OLD).join("claude/skills/review/refs"),
        sandbox.path(".claude/skills/refs"),
    )
    .unwrap();
    sandbox.edit(".claude/skills/review/refs/guide.md", "my guide\n");
    let status = sandbox.ok(&["ai", "status", "--json", "--read-only"]);
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["edited"].as_array().unwrap().len(), 1, "{status}");

    let out = sandbox.ok(&["ai", "reinstall"]);

    assert_eq!(
        sandbox.saved(),
        expect(&[(".claude/skills/review/refs/guide.md", "my guide\n")])
    );
    let lines = saved_lines(&out);
    assert_eq!(lines.len(), 1, "{}", text(&out));
    assert!(
        lines[0].contains("Saved 1 edited agent file in"),
        "{lines:?}"
    );
    assert_eq!(
        sandbox.read(".claude/skills/review/SKILL.md"),
        "new review\n"
    );
}

#[test]
fn unchanged_files_are_never_saved() {
    for kind in [Kind::Symlink, Kind::HardLink] {
        let sandbox = Sandbox::on_an_old_version(kind);

        let out = sandbox.ok(&["ai", "reinstall"]);

        assert_eq!(sandbox.read(".claude/agents/a.md"), "new a\n");
        assert!(saved_lines(&out).is_empty(), "{}", text(&out));
        assert!(!sandbox.backups().exists());
    }
}

#[test]
fn a_saved_file_put_under_a_new_name_stays_for_good() {
    for kind in [Kind::Symlink, Kind::HardLink] {
        let sandbox = Sandbox::on_an_old_version(kind);
        sandbox.edit(".claude/agents/a.md", "my a\n");
        sandbox.edit(".claude/skills/review/SKILL.md", "my review\n");
        let whole = Command::new("cp")
            .arg("-RL")
            .arg(sandbox.path(".claude/skills/review"))
            .arg(sandbox.path(".claude/skills/whole"))
            .status()
            .unwrap();
        assert!(whole.success());

        let out = sandbox.ok(&["ai", "status"]);
        assert!(
            text(&out).contains("put the saved file in"),
            "{}",
            text(&out)
        );
        let saved = fs::read_dir(sandbox.backups()).unwrap().next().unwrap();
        let saved = saved.unwrap().path().join(".claude");
        fs::copy(
            saved.join("agents/a.md"),
            sandbox.path(".claude/agents/my-a.md"),
        )
        .unwrap();
        fs::create_dir(sandbox.path(".claude/skills/my-review")).unwrap();
        fs::copy(
            saved.join("skills/review/SKILL.md"),
            sandbox.path(".claude/skills/my-review/SKILL.md"),
        )
        .unwrap();
        sandbox.ok(&["ai", "status"]);
        sandbox.ok(&["ai", "reinstall"]);

        assert_eq!(sandbox.read(".claude/agents/a.md"), "new a\n");
        assert_eq!(sandbox.read(".claude/agents/my-a.md"), "my a\n");
        for skill in ["my-review", "whole"] {
            let live = format!(".claude/skills/{skill}/SKILL.md");
            assert_eq!(sandbox.read(&live), "my review\n");
        }
        assert_eq!(sandbox.read(".claude/skills/whole/run.sh"), "old run\n");
    }
}

/// No network at all, so a failed download is certain and GitHub is never called.
fn offline() -> Option<Vec<&'static str>> {
    let prefix = if cfg!(target_os = "macos") {
        vec![
            "sandbox-exec",
            "-p",
            "(version 1)(allow default)(deny network*)",
        ]
    } else {
        vec!["unshare", "--user", "--net", "--map-root-user", "--"]
    };
    Command::new(prefix[0])
        .args(&prefix[1..])
        .arg("true")
        .output()
        .is_ok_and(|out| out.status.success())
        .then_some(prefix)
}

#[test]
fn a_failed_download_leaves_the_edit_live_and_no_backup() {
    let Some(offline) = offline() else {
        eprintln!("skipping: the network can't be cut off here");
        return;
    };
    let sandbox = Sandbox::on_an_old_version(Kind::Symlink);
    sandbox.ok(&["ai", "reinstall"]);
    // The current version's own copy, so only a download can repair it.
    sandbox.edit(".claude/agents/a.md", "my a\n");

    let startup = sandbox.run_under(&offline, &["ai", "status", "--json"]);
    assert!(startup.status.success(), "{}", text(&startup));
    serde_json::from_slice::<serde_json::Value>(&startup.stdout).unwrap();
    let forced = sandbox.run_under(&offline, &["ai", "reinstall", "--force"]);
    assert!(!forced.status.success(), "{}", text(&forced));

    for out in [startup, forced] {
        assert!(text(&out).contains("Could not check"), "{}", text(&out));
        assert!(saved_lines(&out).is_empty(), "{}", text(&out));
    }
    assert_eq!(sandbox.read(".claude/agents/a.md"), "my a\n");
    assert!(!sandbox.backups().exists());
}

#[test]
fn startup_warns_and_carries_on_when_the_backup_fails() {
    let Some(offline) = offline() else {
        eprintln!("skipping: the network can't be cut off here");
        return;
    };
    let sandbox = Sandbox::on_an_old_version(Kind::HardLink);
    sandbox.edit(".claude/agents/a.md", "my a\n");
    write(&sandbox.backups(), "in the way\n");

    let out = sandbox.run_under(&offline, &["ai", "status", "--json"]);

    assert!(out.status.success(), "{}", text(&out));
    serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr.matches("could not back up").count(), 1, "{stderr}");
    assert!(!stderr.contains("Could not check"), "{stderr}");
    assert!(stderr.contains("agent-backups"), "{stderr}");
    assert_eq!(sandbox.read(".claude/agents/a.md"), "my a\n");
}

#[test]
fn startup_saves_the_edit_and_keeps_stdout_json() {
    let sandbox = Sandbox::on_an_old_version(Kind::HardLink);
    sandbox.edit(".claude/agents/a.md", "my a\n");

    let out = sandbox.ok(&["ai", "status", "--json"]);

    let status: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(status["installed"], true);
    assert_eq!(saved_lines(&out).len(), 1, "{}", text(&out));
    assert_eq!(
        sandbox.saved(),
        expect(&[(".claude/agents/a.md", "my a\n")])
    );
}

#[test]
fn resolving_a_conflict_saves_edits_elsewhere_too() {
    let sandbox = Sandbox::on_an_old_version(Kind::Symlink);
    sandbox.edit(".claude/skills/review/SKILL.md", "my review\n");
    // The conflict and the edit share a name.
    fs::remove_file(sandbox.path(".claude/skills/review")).unwrap();
    write(
        &sandbox.path(".claude/skills/review/SKILL.md"),
        "personal\n",
    );
    let path = sandbox.path(".claude/skills/review").display().to_string();

    let out = sandbox.ok(&["ai", "resolve", "--json", "--no-backup", "--replace", &path]);

    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["replaced"][0]["backup"], serde_json::Value::Null);
    assert_eq!(saved_lines(&out).len(), 1, "{}", text(&out));
    assert_eq!(
        sandbox.saved(),
        expect(&[(".claude/skills/review/SKILL.md", "my review\n")])
    );
}

#[test]
fn a_backup_that_cannot_be_made_stops_before_any_change() {
    for kind in [Kind::Symlink, Kind::HardLink] {
        let sandbox = Sandbox::on_an_old_version(kind);
        sandbox.edit(".claude/agents/a.md", "my a\n");
        write(&sandbox.backups(), "in the way\n");
        write(&sandbox.config.join(".agents.lock"), "");
        let before = sandbox.state();

        let out = sandbox.run(&["ai", "reinstall"]);

        assert!(!out.status.success(), "{}", text(&out));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("could not back up"), "{stderr}");
        assert!(stderr.contains("agent-backups"), "{stderr}");
        assert_eq!(sandbox.state(), before);
    }
}

#[test]
fn a_later_failure_leaves_the_edit_live_and_no_backup() {
    for kind in [Kind::Symlink, Kind::HardLink] {
        let sandbox = Sandbox::on_an_old_version(kind);
        sandbox.edit(".claude/agents/a.md", "my a\n");
        write(&sandbox.config.join(".agents.lock"), "");
        // The last link folder refuses, after the others are relinked.
        let last = sandbox.path(".codex/skills");
        fs::remove_file(last.join("review")).unwrap();
        for (target, name) in [(VERSION, "review"), (OLD, "dropped")] {
            symlink(
                sandbox.store(target).join("claude/skills").join(name),
                last.join(name),
            )
            .unwrap();
        }
        let before = sandbox.state();
        fs::set_permissions(&last, fs::Permissions::from_mode(0o555)).unwrap();

        let out = sandbox.run(&["ai", "reinstall"]);
        fs::set_permissions(&last, fs::Permissions::from_mode(0o755)).unwrap();

        assert!(!out.status.success(), "{}", text(&out));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(".codex/skills"),
            "{}",
            text(&out)
        );
        assert!(!text(&out).contains("Saved"), "{}", text(&out));
        assert_eq!(sandbox.state(), before);
        assert!(!sandbox.backups().exists());
    }
}

#[test]
fn an_edit_already_saved_is_not_saved_again() {
    let sandbox = Sandbox::on_an_old_version(Kind::Symlink);
    sandbox.edit(".claude/agents/a.md", "my a\n");
    sandbox.ok(&["ai", "reinstall"]);
    // Back on the edited old copy, as after a pin.
    let live = sandbox.path(".claude/agents/a.md");
    fs::remove_file(&live).unwrap();
    symlink(sandbox.store(OLD).join("claude/agents/a.md"), &live).unwrap();

    let same = sandbox.ok(&["ai", "reinstall"]);

    assert!(text(&same).contains("already saved"), "{}", text(&same));
    assert_eq!(
        sandbox.saved(),
        expect(&[(".claude/agents/a.md", "my a\n")])
    );

    // A newer edit is a different one.
    fs::remove_file(&live).unwrap();
    symlink(sandbox.store(OLD).join("claude/agents/a.md"), &live).unwrap();
    sandbox.edit(".claude/agents/a.md", "my second a\n");
    sandbox.ok(&["ai", "reinstall"]);
    assert_eq!(fs::read_dir(sandbox.backups()).unwrap().count(), 2);
}

#[test]
fn edits_to_one_name_in_two_old_versions_are_both_saved() {
    let sandbox = Sandbox::on_an_old_version(Kind::HardLink);
    // What a crash mid-update leaves: the old version, set aside.
    let aside = ".hyprlayer-activation-x1/previous";
    sandbox.bundle(
        aside,
        "claude",
        &[
            ("agents/a.md", "older a\n"),
            ("skills/review/SKILL.md", "older review\n"),
        ],
    );
    let shared = sandbox.path(".agents/skills/review");
    fs::remove_file(&shared).unwrap();
    symlink(sandbox.store(aside).join("claude/skills/review"), &shared).unwrap();
    sandbox.edit(".claude/skills/review/SKILL.md", "my review\n");
    sandbox.edit(".agents/skills/review/SKILL.md", "my other review\n");

    let out = sandbox.ok(&["ai", "reinstall"]);

    assert_eq!(
        sandbox.saved(),
        expect(&[
            ("0.0.1/.claude/skills/review/SKILL.md", "my review\n"),
            (
                ".hyprlayer-activation-x1/previous/.claude/skills/review/SKILL.md",
                "my other review\n"
            ),
        ]),
        "{}",
        text(&out)
    );
}

#[test]
fn a_version_without_a_usable_manifest_saves_all_it_cannot_recognise() {
    for manifest in [None, Some("{ not json")] {
        let sandbox = Sandbox::on_an_old_version(Kind::Symlink);
        sandbox.edit(".claude/agents/a.md", "my a\n");
        // Known from the new version, so provably not an edit.
        sandbox.edit(".claude/skills/review/run.sh", "new run\n");
        let path = sandbox.store(OLD).join("claude/manifest.json");
        match manifest {
            None => fs::remove_file(path).unwrap(),
            Some(body) => fs::write(path, body).unwrap(),
        }

        sandbox.ok(&["ai", "reinstall"]);

        assert_eq!(
            sandbox.saved(),
            expect(&[
                (".claude/agents/a.md", "my a\n"),
                (".claude/agents/gone.md", "old gone\n"),
                (".claude/skills/review/SKILL.md", "old review\n"),
            ])
        );
    }
}

#[test]
fn status_lists_files_edited_in_place_without_writing() {
    for kind in [Kind::Symlink, Kind::HardLink] {
        let sandbox = Sandbox::on_an_old_version(kind);
        let status = || {
            let out = sandbox.ok(&["ai", "status", "--read-only"]);
            String::from_utf8(out.stdout).unwrap()
        };
        assert!(!status().contains("edited"), "{}", status());
        sandbox.edit(".claude/agents/a.md", "my a\n");
        sandbox.edit(".codex/skills/review/notes.txt", "my notes\n");
        let before = files(&sandbox.home);

        let out = status();

        let listed: Vec<_> = out
            .lines()
            .skip_while(|line| !line.contains("edited"))
            .skip(1)
            .take(2)
            .map(|line| PathBuf::from(line.trim()))
            .collect();
        assert_eq!(
            listed,
            [
                sandbox.path(".claude/agents/a.md"),
                sandbox.path(".claude/skills/review/notes.txt"),
            ],
            "{out}"
        );
        assert_eq!(files(&sandbox.home), before);
    }
}

#[test]
fn status_json_names_each_edited_file_and_every_provider_that_reads_it() {
    for kind in [Kind::Symlink, Kind::HardLink] {
        let sandbox = Sandbox::on_an_old_version(kind);
        let edited = || {
            let out = sandbox.ok(&["ai", "status", "--json", "--read-only"]);
            let status: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            status["edited"].clone()
        };
        let entry = |live: &str, affects: &[&str]| serde_json::json!({ "path": sandbox.path(live), "affects": affects });
        assert_eq!(edited(), serde_json::json!([]));

        sandbox.edit(".claude/agents/a.md", "my a\n");
        sandbox.edit(".codex/agents/a.toml", "name = \"mine\"\n");
        sandbox.edit(".codex/skills/review/SKILL.md", "my review\n");
        sandbox.edit(".agents/skills/review/notes.txt", "my notes\n");
        let before = files(&sandbox.home);
        let everyone = ["claude", "codex", "opencode", "antigravity"];
        assert_eq!(
            edited(),
            serde_json::json!([
                entry(".claude/agents/a.md", &["claude"]),
                entry(".claude/skills/review/SKILL.md", &everyone),
                entry(".claude/skills/review/notes.txt", &everyone),
                entry(".codex/agents/a.toml", &["codex"]),
            ])
        );
        assert_eq!(files(&sandbox.home), before);

        // Claude Code now reads a personal skill here, not the edited one.
        fs::remove_file(sandbox.path(".claude/skills/review")).unwrap();
        write(&sandbox.path(".claude/skills/review/SKILL.md"), "mine\n");
        let shared = ["codex", "opencode", "antigravity"];
        assert_eq!(
            edited()[0],
            entry(".agents/skills/review/SKILL.md", &shared)
        );
    }
}

#[test]
fn status_json_lists_a_file_it_cannot_read_and_the_others() {
    let sandbox = Sandbox::on_an_old_version(Kind::Symlink);
    sandbox.edit(".claude/skills/review/notes.txt", "my notes\n");
    let locked = sandbox.path(".claude/skills/review/SKILL.md");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

    let out = sandbox.ok(&["ai", "status", "--json", "--read-only"]);

    let status: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let paths: Vec<_> = status["edited"]
        .as_array()
        .unwrap()
        .iter()
        .map(|edit| PathBuf::from(edit["path"].as_str().unwrap()))
        .collect();
    assert_eq!(
        paths,
        [
            sandbox.path(".claude/skills/review/SKILL.md"),
            sandbox.path(".claude/skills/review/notes.txt"),
        ]
    );
}

const SHARED: &str = ".agents/skills";

/// The older version, with a whole folder swapped for their own link into `version`.
fn with_a_linked_folder(folder: &str, version: &str, stored: &str) -> Sandbox {
    let sandbox = Sandbox::on_an_old_version(Kind::Symlink);
    let live = sandbox.path(folder);
    fs::remove_dir_all(&live).unwrap();
    symlink(sandbox.store(version).join(stored), &live).unwrap();
    sandbox
}

fn edited(sandbox: &Sandbox) -> serde_json::Value {
    let out = sandbox.ok(&["ai", "status", "--json", "--read-only"]);
    let status: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    status["edited"].clone()
}

#[test]
fn status_json_lists_an_edit_below_a_linked_folder_once_with_every_reader() {
    let entry = |sandbox: &Sandbox, live: &str, affects: &[&str]| serde_json::json!([{ "path": sandbox.path(live), "affects": affects }]);
    let shared = ["codex", "opencode", "antigravity"];
    let everyone = ["claude", "codex", "opencode", "antigravity"];
    for keep in [false, true] {
        // Only this folder reads the version it points to.
        let alone = with_a_linked_folder(SHARED, OLD, "claude/skills");
        let settle = |sandbox: &Sandbox| {
            sandbox.run(&["ai", "reinstall"]);
            if keep {
                let path = sandbox.path(SHARED).display().to_string();
                sandbox.ok(&["ai", "resolve", "--keep", &path]);
            }
        };
        settle(&alone);
        assert_eq!(edited(&alone), serde_json::json!([]));
        alone.edit(".agents/skills/review/SKILL.md", "my review\n");
        let listed = entry(&alone, ".agents/skills/review/SKILL.md", &shared);
        assert_eq!(edited(&alone), listed, "keep: {keep}");

        // The other folders link the same skill of the current version.
        let current = with_a_linked_folder(SHARED, VERSION, "claude/skills");
        settle(&current);
        current.edit(".agents/skills/review/SKILL.md", "my review\n");
        let listed = entry(&current, ".claude/skills/review/SKILL.md", &everyone);
        assert_eq!(edited(&current), listed, "keep: {keep}");
    }

    let agents = with_a_linked_folder(".claude/agents", OLD, "claude/agents");
    agents.edit(".claude/agents/a.md", "my a\n");
    let listed = entry(&agents, ".claude/agents/a.md", &["claude"]);
    assert_eq!(edited(&agents), listed);
}

#[test]
fn replacing_a_linked_folder_saves_the_edits_only_it_reached() {
    for backup in [true, false] {
        let sandbox = with_a_linked_folder(SHARED, OLD, "claude/skills");
        sandbox.run(&["ai", "reinstall"]);
        sandbox.edit(".agents/skills/review/SKILL.md", "my review\n");
        let path = sandbox.path(SHARED).display().to_string();
        let mut args = vec!["ai", "resolve", "--json", "--replace", &path];
        if !backup {
            args.push("--no-backup");
        }

        let out = sandbox.ok(&args);

        assert_eq!(saved_lines(&out).len(), 1, "{}", text(&out));
        let saved: Vec<_> = files(&sandbox.backups())
            .into_iter()
            .filter(|(_, body)| body == "my review\n")
            .map(|(path, _)| path)
            .collect();
        assert_eq!(saved.len(), 1, "{saved:?}");
        assert!(saved[0].ends_with(".claude/skills/review/SKILL.md"));
        assert_eq!(
            sandbox.read(".agents/skills/review/SKILL.md"),
            "new review\n"
        );
    }
}

#[test]
fn replacing_a_linked_folder_leaves_a_live_edit_unsaved() {
    let sandbox = with_a_linked_folder(SHARED, VERSION, "claude/skills");
    sandbox.run(&["ai", "reinstall"]);
    sandbox.edit(".agents/skills/review/notes.txt", "my notes\n");
    let path = sandbox.path(SHARED).display().to_string();

    let out = sandbox.ok(&["ai", "resolve", "--json", "--replace", &path]);

    assert!(saved_lines(&out).is_empty(), "{}", text(&out));
    assert_eq!(
        sandbox.read(".agents/skills/review/notes.txt"),
        "my notes\n"
    );
}

#[test]
fn an_edit_below_a_linked_folder_outlives_an_upgrade_a_reinstall_and_a_keep() {
    for (version, live) in [
        (OLD, ".agents/skills/review/SKILL.md"),
        (VERSION, ".agents/skills/review/notes.txt"),
    ] {
        let sandbox = with_a_linked_folder(SHARED, version, "claude/skills");
        sandbox.edit(live, "mine\n");
        let path = sandbox.path(SHARED).display().to_string();

        for args in [
            &["ai", "reinstall"][..],
            &["ai", "resolve", "--keep", &path],
            &["ai", "reinstall"],
            &["ai", "status"],
        ] {
            sandbox.run(args);
            assert_eq!(sandbox.read(live), "mine\n", "{version} {args:?}");
            assert_eq!(edited(&sandbox).as_array().unwrap().len(), 1);
        }
    }
}

/// An edited version can't be linked from until a reinstall has replaced it.
#[test]
fn resolving_a_linked_folder_of_an_edited_version_changes_nothing() {
    let sandbox = with_a_linked_folder(SHARED, VERSION, "claude/skills");
    sandbox.run(&["ai", "reinstall"]);
    sandbox.edit(".agents/skills/review/SKILL.md", "mine\n");
    let path = sandbox.path(SHARED).display().to_string();
    let before = sandbox.state();

    for flag in ["--keep", "--replace"] {
        let out = sandbox.run(&["ai", "resolve", flag, &path]);
        assert!(!out.status.success(), "{}", text(&out));
        assert_eq!(sandbox.state(), before);
    }
}

#[test]
#[ignore = "downloads the 1.6.5 bundle from GitHub"]
fn downloads_save_an_edit_below_a_linked_folder() {
    let live = ".agents/skills/code_review/SKILL.md";
    for force in [false, true] {
        for keep in [false, true] {
            let sandbox = Sandbox::on_an_old_version(Kind::Symlink);
            let mut args = vec!["ai", "reinstall", "--version", "1.6.5"];
            sandbox.ok(&[&args[..], &["--force"]].concat());
            fs::remove_dir_all(sandbox.path(SHARED)).unwrap();
            symlink(
                sandbox.store("1.6.5").join("claude/skills"),
                sandbox.path(SHARED),
            )
            .unwrap();
            if keep {
                let path = sandbox.path(SHARED).display().to_string();
                sandbox.ok(&["ai", "resolve", "--keep", &path]);
            }
            sandbox.edit(live, "mine\n");
            if force {
                args.push("--force");
            }

            let out = sandbox.run(&args);

            assert_eq!(saved_lines(&out).len(), 1, "{}", text(&out));
            assert_eq!(
                sandbox.saved(),
                expect(&[(".claude/skills/code_review/SKILL.md", "mine\n")])
            );
            assert_ne!(sandbox.read(live), "mine\n");
        }
    }
}

#[test]
#[ignore = "downloads the 1.6.5 bundle from GitHub"]
fn a_forced_download_leaves_an_edit_below_a_folder_linked_to_an_older_version() {
    let sandbox = with_a_linked_folder(SHARED, OLD, "claude/skills");
    let live = ".agents/skills/review/SKILL.md";
    sandbox.edit(live, "mine\n");

    let out = sandbox.run(&["ai", "reinstall", "--force", "--version", "1.6.5"]);

    // Not any failure: the download must have worked.
    assert!(text(&out).contains("incomplete"), "{}", text(&out));
    assert_eq!(sandbox.read(live), "mine\n");
    assert_eq!(edited(&sandbox).as_array().unwrap().len(), 1);
}

/// Only a download replaces a version with a fresh copy of itself.
#[test]
#[ignore = "downloads the 1.6.5 and 1.6.4 bundles from GitHub"]
fn downloads_save_edits_before_replacing_or_leaving_a_version() {
    let sandbox = Sandbox::on_an_old_version(Kind::Symlink);
    let force = ["ai", "reinstall", "--force", "--version", "1.6.5"];
    let linked = ".claude/agents/adjudicator.md";
    let hard = ".claude/agents/cartographer.md";
    let added = ".claude/skills/code_review/notes.txt";
    sandbox.ok(&force);
    assert!(!sandbox.backups().exists());
    fs::remove_file(sandbox.path(hard)).unwrap();
    fs::hard_link(
        sandbox.store("1.6.5").join("claude/agents/cartographer.md"),
        sandbox.path(hard),
    )
    .unwrap();
    let original = [linked, hard].map(|live| sandbox.read(live));
    let edits = [(linked, "mine\n"), (hard, "my hard\n"), (added, "notes\n")];
    for (live, body) in edits {
        sandbox.edit(live, body);
    }

    // The last link folder refuses, after the version was replaced.
    let last = sandbox.path(".codex/skills");
    symlink(
        sandbox.store(OLD).join("claude/skills/dropped"),
        last.join("dropped"),
    )
    .unwrap();
    let before = sandbox.state();
    fs::set_permissions(&last, fs::Permissions::from_mode(0o555)).unwrap();
    let failed = sandbox.run(&force);
    fs::set_permissions(&last, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!failed.status.success(), "{}", text(&failed));
    assert!(text(&failed).contains(".codex/skills"), "{}", text(&failed));
    assert!(saved_lines(&failed).is_empty(), "{}", text(&failed));
    assert_eq!(sandbox.state(), before);

    let startup = sandbox.ok(&["ai", "status", "--json"]);
    serde_json::from_slice::<serde_json::Value>(&startup.stdout).unwrap();
    assert_eq!(saved_lines(&startup).len(), 1, "{}", text(&startup));
    assert_eq!(sandbox.saved(), expect(&edits));
    assert_eq!([linked, hard].map(|live| sandbox.read(live)), original);
    assert!(!sandbox.path(added).exists());

    fs::remove_dir_all(sandbox.backups()).unwrap();
    sandbox.edit(linked, "mine again\n");
    let moved = sandbox.ok(&["ai", "reinstall", "--force", "--version", "1.6.4"]);
    assert_eq!(saved_lines(&moved).len(), 1, "{}", text(&moved));
    assert_eq!(sandbox.saved(), expect(&[(linked, "mine again\n")]));
    assert!(
        fs::read_link(sandbox.path(linked))
            .unwrap()
            .starts_with(sandbox.store("1.6.4"))
    );
}

#[test]
fn an_edit_inside_a_folder_that_sits_in_the_store_is_listed() {
    let sandbox = with_a_linked_folder(".agents", OLD, "claude");
    sandbox.run(&["ai", "reinstall"]);
    assert_eq!(edited(&sandbox), serde_json::json!([]));

    sandbox.edit(".agents/skills/review/SKILL.md", "my review\n");

    assert_eq!(
        edited(&sandbox),
        serde_json::json!([{
            "path": sandbox.path(".agents/skills/review/SKILL.md"),
            "affects": ["codex", "opencode", "antigravity"],
        }])
    );
}

#[test]
fn replacing_a_folder_linked_too_high_saves_only_what_goes_out_of_use() {
    let sandbox = with_a_linked_folder(SHARED, VERSION, "claude");
    sandbox.run(&["ai", "reinstall"]);
    write(&sandbox.path(".agents/skills/mine/SKILL.md"), "mine\n");
    // Below the folder that is linked again, so still in use.
    sandbox.edit(".agents/skills/skills/review/notes.txt", "my notes\n");
    let path = sandbox.path(SHARED).display().to_string();

    let out = sandbox.ok(&["ai", "resolve", "--json", "--replace", &path]);

    assert_eq!(saved_lines(&out).len(), 1, "{}", text(&out));
    let folders: Vec<_> = fs::read_dir(sandbox.backups()).unwrap().collect();
    assert_eq!(folders.len(), 1, "one run makes one backup folder");
    let saved = files(&sandbox.backups());
    let bodies: Vec<_> = saved.values().filter(|b| !b.starts_with("link")).collect();
    assert_eq!(bodies, ["mine\n"], "{saved:?}");
    assert_eq!(
        sandbox.read(".agents/skills/review/notes.txt"),
        "my notes\n"
    );
}

#[test]
fn a_replaced_skill_and_an_edit_of_the_same_name_share_one_backup_folder() {
    let sandbox = Sandbox::on_an_old_version(Kind::Symlink);
    sandbox.edit(".claude/skills/review/SKILL.md", "my review\n");
    fs::remove_file(sandbox.path(".claude/skills/review")).unwrap();
    write(
        &sandbox.path(".claude/skills/review/SKILL.md"),
        "personal\n",
    );
    let path = sandbox.path(".claude/skills/review").display().to_string();

    sandbox.ok(&["ai", "resolve", "--replace", &path]);

    assert_eq!(
        sandbox.saved(),
        expect(&[
            (".claude/skills/review/SKILL.md", "personal\n"),
            ("edited/.claude/skills/review/SKILL.md", "my review\n"),
        ])
    );
}

#[test]
fn status_shows_an_edit_where_its_backup_will_be() {
    let sandbox = Sandbox::on_an_old_version(Kind::Symlink);
    // One name on each side, whichever the folder lists first.
    for name in ["aaa", "zzz"] {
        symlink(
            sandbox.store(OLD).join("claude/skills/review"),
            sandbox.path(".claude/skills").join(name),
        )
        .unwrap();
    }
    sandbox.edit(".claude/skills/aaa/SKILL.md", "my review\n");
    let listed = edited(&sandbox);

    sandbox.ok(&["ai", "reinstall"]);

    let saved = sandbox.saved();
    let [backup] = saved.keys().collect::<Vec<_>>()[..] else {
        panic!("{saved:?}");
    };
    assert_eq!(listed.as_array().unwrap().len(), 1, "{listed}");
    assert_eq!(listed[0]["path"], serde_json::json!(sandbox.path(backup)));
}

#[test]
fn the_skip_variable_leaves_agent_files_to_the_next_normal_command() {
    const SKIP: &str = "HYPRLAYER_SKIP_AGENT_CHECK";
    let sandbox = Sandbox::on_an_old_version(Kind::Symlink);
    sandbox.edit(".claude/agents/a.md", "my a\n");
    let before = sandbox.state();

    let out = sandbox.run_with(&[(SKIP, "1")], &[], &["thoughts", "sync"]);

    assert!(!text(&out).contains("agent"), "{}", text(&out));
    assert_eq!(sandbox.state(), before);
    // A saved time would delay the next command's check.
    let config = fs::read_to_string(sandbox.config.join("config.json")).unwrap();
    let config: serde_json::Value = serde_json::from_str(&config).unwrap();
    assert!(config["lastAgentCheck"].is_null(), "{config}");

    sandbox.run_with(&[(SKIP, "0")], &[], &["thoughts", "sync"]);
    assert_eq!(sandbox.read(".claude/agents/a.md"), "new a\n");
    assert_eq!(
        sandbox.saved(),
        expect(&[(".claude/agents/a.md", "my a\n")])
    );

    let asked = Sandbox::on_an_old_version(Kind::Symlink);
    asked.run_with(&[(SKIP, "1")], &[], &["ai", "reinstall"]);
    assert_eq!(asked.read(".claude/agents/a.md"), "new a\n");
}

#[test]
fn the_skip_variable_leaves_the_stop_hook_to_commands_that_ask_for_it() {
    let skip = [("HYPRLAYER_SKIP_AGENT_CHECK", "1")];
    let hook = "record-from-hook";
    for settings in [None, Some("{\"mine\": true}\n")] {
        for asks in [&["telemetry", "on"][..], &["ai", "reinstall"]] {
            let sandbox = Sandbox::on_an_old_version(Kind::Symlink);
            let config = serde_json::json!({
                "version": 4,
                "disableUpdateCheck": true,
                "telemetry": {
                    "mode": "anonymous",
                    "installationId": "11111111-2222-3333-4444-555555555555",
                    "deviceSalt": "deadbeefdeadbeefdeadbeefdeadbeef",
                    "lastEnrollmentCheck": 9_999_999_999u64
                }
            });
            write(&sandbox.config.join("config.json"), &config.to_string());
            if let Some(body) = settings {
                write(&sandbox.path(".claude/settings.json"), body);
            }
            let agent_files = || {
                let mut all = sandbox.state();
                // Telemetry still records the command itself.
                all.retain(|path, _| !path.contains("hyprlayer/telemetry/"));
                all
            };
            let before = agent_files();

            let out = sandbox.run_with(&skip, &[], &["thoughts", "sync"]);

            assert_eq!(agent_files(), before, "{}", text(&out));
            for word in ["agent", "hook"] {
                assert!(!text(&out).contains(word), "{}", text(&out));
            }

            let asked = sandbox.run_with(&skip, &[], asks);
            assert!(asked.status.success(), "{}", text(&asked));
            assert!(sandbox.read(".claude/settings.json").contains(hook));
        }
    }
}
