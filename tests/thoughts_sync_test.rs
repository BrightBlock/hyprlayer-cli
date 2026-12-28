//! `thoughts sync` fails, with git's own message, when the remote refuses the
//! push or the pull cannot rebase, instead of warning and exiting 0.

mod common;
use common::*;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

struct Fixture {
    _dir: tempfile::TempDir,
    profile: PathBuf,
    code: PathBuf,
    thoughts: PathBuf,
    remote: PathBuf,
    config: PathBuf,
}

fn git(profile: &Path, cwd: &Path, args: &[&str]) -> String {
    let out = isolate(&mut Command::new("git"), profile)
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn fixture() -> Fixture {
    let f = unpushed_fixture();
    git(
        &f.profile,
        &f.thoughts,
        &["push", "--quiet", "--set-upstream", "origin", "main"],
    );
    f
}

/// A thoughts repo whose `origin` is a bare, empty remote it has never pushed to.
fn unpushed_fixture() -> Fixture {
    let (dir, profile) = isolated_dirs();
    std::fs::write(
        profile.join(".gitconfig"),
        "[user]\n\tname = sandbox\n\temail = sandbox@example.com\n[init]\n\tdefaultBranch = main\n",
    )
    .unwrap();
    let remote = profile.join("remote.git");
    let thoughts = profile.join("thoughts");
    let code = profile.join("code");
    git(
        &profile,
        &profile,
        &["init", "--quiet", "--bare", "remote.git"],
    );
    git(&profile, &profile, &["init", "--quiet", "thoughts"]);
    std::fs::write(thoughts.join("seed.md"), "seed\n").unwrap();
    git(&profile, &thoughts, &["add", "--all"]);
    git(&profile, &thoughts, &["commit", "--quiet", "-m", "seed"]);
    git(
        &profile,
        &thoughts,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    std::fs::create_dir_all(code.join("thoughts")).unwrap();
    git(&profile, &code, &["init", "--quiet"]);

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let config = serde_json::json!({
        "version": 4,
        "lastAgentCheck": now,
        "agentsPinnedVersion": "9.9.9",
        "disableUpdateCheck": true,
        "thoughts": { "user": "sandbox", "backend": { "kind": "git",
            "thoughtsRepo": thoughts.to_str().unwrap(), "reposDir": "repos", "globalDir": "global" } },
        "telemetry": { "mode": "off", "installationId": "deadbeef-dead-beef-dead-beefdeadbeef",
            "deviceSalt": "00000000000000000000000000000000", "apiKeySource": "default",
            "lastFlush": 0, "lastConfigRefresh": 0, "lastEnrollmentCheck": 9_999_999_999u64 }
    });
    let config_path = profile.join("config.json");
    std::fs::write(&config_path, config.to_string()).unwrap();
    Fixture {
        _dir: dir,
        profile,
        code,
        thoughts,
        remote,
        config: config_path,
    }
}

impl Fixture {
    fn sync(&self) -> Output {
        run_in(
            &self.profile,
            &self.code,
            &[
                "thoughts",
                "sync",
                "--config-file",
                self.config.to_str().unwrap(),
            ],
        )
    }

    fn note(&self, name: &str, body: &str) {
        std::fs::write(self.thoughts.join(name), body).unwrap();
    }

    fn head(&self, dir: &Path) -> String {
        git(&self.profile, dir, &["rev-parse", "main"])
    }

    #[cfg(unix)]
    fn reject_pushes(&self, message: &str) {
        use std::os::unix::fs::PermissionsExt;
        let hook = self.remote.join("hooks").join("pre-receive");
        std::fs::write(&hook, format!("#!/bin/sh\necho '{message}' >&2\nexit 1\n")).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Lands a commit on the remote from a second clone, so the local repo is behind.
    fn commit_on_remote(&self, name: &str, body: &str) {
        let other = self.profile.join("other");
        if !other.exists() {
            git(
                &self.profile,
                &self.profile,
                &["clone", "--quiet", self.remote.to_str().unwrap(), "other"],
            );
        }
        git(&self.profile, &other, &["pull", "--quiet"]);
        std::fs::write(other.join(name), body).unwrap();
        git(&self.profile, &other, &["add", "--all"]);
        git(&self.profile, &other, &["commit", "--quiet", "-m", name]);
        git(&self.profile, &other, &["push", "--quiet"]);
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[cfg(unix)]
#[test]
fn a_push_refused_by_a_hook_fails_with_the_hooks_message_and_retries_next_time() {
    let f = fixture();
    f.reject_pushes("policy: pushes are frozen");
    f.note("a.md", "a\n");

    let out = f.sync();
    assert!(!out.status.success(), "sync exited 0: {}", stderr(&out));
    assert!(stderr(&out).contains("git push failed"), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("policy: pushes are frozen"),
        "{}",
        stderr(&out)
    );
    assert_ne!(f.head(&f.thoughts), f.head(&f.remote));

    std::fs::remove_file(f.remote.join("hooks").join("pre-receive")).unwrap();
    let out = f.sync();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(f.head(&f.thoughts), f.head(&f.remote));
}

#[test]
fn a_remote_ahead_without_conflict_is_rebased_and_pushed() {
    let f = fixture();
    f.commit_on_remote("theirs.md", "theirs\n");
    f.note("ours.md", "ours\n");

    let out = f.sync();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(f.head(&f.thoughts), f.head(&f.remote));
    assert!(f.thoughts.join("theirs.md").exists());
}

#[test]
fn a_conflicting_remote_fails_and_leaves_no_rebase_in_progress() {
    let f = fixture();
    f.commit_on_remote("seed.md", "theirs\n");
    f.note("seed.md", "ours\n");

    let out = f.sync();
    assert!(!out.status.success(), "sync exited 0: {}", stderr(&out));
    assert!(
        stderr(&out).contains("rebase was aborted"),
        "{}",
        stderr(&out)
    );
    assert!(stderr(&out).contains("CONFLICT"), "{}", stderr(&out));
    let git_dir = f.thoughts.join(".git");
    assert!(!git_dir.join("rebase-merge").exists());
    assert!(!git_dir.join("rebase-apply").exists());
    assert!(
        git(&f.profile, &f.thoughts, &["log", "-1", "--format=%s"]).starts_with("Sync thoughts")
    );
    assert_eq!(
        std::fs::read_to_string(f.thoughts.join("seed.md")).unwrap(),
        "ours\n"
    );
}

#[test]
fn a_first_sync_to_an_empty_remote_pushes_and_sets_the_upstream() {
    let f = unpushed_fixture();
    f.note("a.md", "a\n");

    let out = f.sync();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(f.head(&f.thoughts), f.head(&f.remote));
    assert_eq!(
        git(
            &f.profile,
            &f.thoughts,
            &["rev-parse", "--abbrev-ref", "main@{upstream}"]
        ),
        "origin/main"
    );

    f.note("b.md", "b\n");
    let out = f.sync();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(f.head(&f.thoughts), f.head(&f.remote));
}

/// In a linked worktree Git gives hooks a GIT_DIR, which sent the notes' pull to the code repo.
#[cfg(unix)]
#[test]
fn a_sync_from_a_commit_hook_only_touches_the_notes_repo() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture();
    std::fs::write(f.code.join("a.txt"), "one\n").unwrap();
    git(&f.profile, &f.code, &["add", "a.txt"]);
    git(&f.profile, &f.code, &["commit", "--quiet", "-m", "one"]);
    let linked = f.profile.join("linked");
    git(
        &f.profile,
        &f.code,
        &["worktree", "add", "--quiet", linked.to_str().unwrap()],
    );
    std::fs::create_dir_all(linked.join("thoughts")).unwrap();
    let hook = f.code.join(".git").join("hooks").join("post-commit");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(
        &hook,
        format!(
            "#!/bin/sh\n'{}' thoughts sync --config-file '{}' > '{}' 2>&1\n",
            hyprlayer_bin(),
            f.config.display(),
            f.profile.join("hook-out").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&hook, PermissionsExt::from_mode(0o755)).unwrap();

    for (name, checkout) in [("main", &f.code), ("linked", &linked)] {
        f.note(&format!("{name}.md"), "note\n");
        std::fs::write(checkout.join("a.txt"), format!("{name}\n")).unwrap();
        git(
            &f.profile,
            checkout,
            &["commit", "--quiet", "--all", "-m", name],
        );
        assert_eq!(
            f.head(&f.remote),
            f.head(&f.thoughts),
            "{name}: {}",
            std::fs::read_to_string(f.profile.join("hook-out")).unwrap()
        );
        let pushed = git(&f.profile, &f.remote, &["ls-tree", "--name-only", "main"]);
        assert!(pushed.contains(&format!("{name}.md")), "{pushed}");
        assert_eq!(git(&f.profile, checkout, &["ls-files"]), "a.txt");
    }
}

/// The rebase replaces the note and drops the version the search copy still holds.
#[test]
fn a_note_merged_by_the_pull_is_searchable_after_the_next_sync() {
    let f = fixture();
    let config = f.config.to_str().unwrap();
    let args = "thoughts init --yes --force --directory code --config-file";
    let args: Vec<_> = args.split(' ').chain([config]).collect();
    let out = run_in(&f.profile, &f.code, &args);
    assert!(out.status.success(), "{}", stderr(&out));
    let name = "repos/code/shared/plan.md";
    let body = |top: &str, end: &str| format!("{top}\n1\n2\n3\n4\n5\n6\n7\n8\n{end}\n");
    f.note(name, &body("top", "end"));
    assert!(f.sync().status.success());

    f.commit_on_remote(name, &body("theirs", "end"));
    f.note(name, &body("top", "ours"));
    for _ in 0..2 {
        let out = f.sync();
        assert!(out.status.success(), "{}", stderr(&out));
    }

    let copy = f.code.join("thoughts/searchable/shared/plan.md");
    let copy = std::fs::read_to_string(copy).unwrap();
    assert_eq!(copy.replace('\r', ""), body("theirs", "ours"));
}
