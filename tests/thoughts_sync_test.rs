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

    fn reject_pushes(&self, message: &str) {
        let hook = self.remote.join("hooks").join("pre-receive");
        std::fs::write(&hook, format!("#!/bin/sh\necho '{message}' >&2\nexit 1\n")).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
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
    f.commit_on_remote("their nöte.md", "theirs\n");
    f.note("our nöte.md", "ours\n");

    let out = f.sync();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(f.head(&f.thoughts), f.head(&f.remote));
    assert!(f.thoughts.join("their nöte.md").exists());

    // Nothing of our own this time, so the pull only moves forward.
    f.commit_on_remote("a later nöte.md", "later\n");
    let theirs = f.head(&f.remote);
    let out = f.sync();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(f.head(&f.thoughts), theirs);
    for name in ["their nöte.md", "our nöte.md", "a later nöte.md"] {
        assert!(f.thoughts.join(name).exists(), "{name}");
    }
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

/// Fails if the pull forgets where this branch left the remote before it was rewritten.
#[test]
fn a_commit_the_remote_dropped_is_not_pushed_back() {
    let f = fixture();
    f.commit_on_remote("dropped.md", "dropped\n");
    assert!(f.sync().status.success());
    let other = f.profile.join("other");
    git(
        &f.profile,
        &other,
        &["reset", "--quiet", "--hard", "HEAD~1"],
    );
    git(&f.profile, &other, &["push", "--quiet", "--force"]);
    f.commit_on_remote("theirs.md", "theirs\n");
    f.note("mine.md", "mine\n");

    let out = f.sync();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(f.head(&f.thoughts), f.head(&f.remote));
    let names = tracked(&f, &f.remote);
    assert!(
        names.contains("mine.md") && names.contains("theirs.md"),
        "{names}"
    );
    assert!(!names.contains("dropped.md"), "{names}");
}

#[test]
fn a_pull_that_cannot_start_fails_with_gits_reason_and_keeps_the_commit() {
    for (state, reason) in [
        ("offline", "does not appear to be a git repository"),
        ("branch gone", "no such ref was fetched"),
    ] {
        let f = fixture();
        if state == "offline" {
            std::fs::rename(&f.remote, f.profile.join("away")).unwrap();
        } else {
            git(&f.profile, &f.remote, &["branch", "-m", "main", "other"]);
        }
        f.note("mine.md", "mine\n");

        let out = f.sync();
        let message = stderr(&out);
        assert!(!out.status.success(), "{state}: sync exited 0");
        assert!(
            message.starts_with("Error: Couldn't pull the notes: "),
            "{message}"
        );
        assert!(message.contains(reason), "{state}: {message}");
        assert!(tracked(&f, &f.thoughts).contains("mine.md"), "{state}");
    }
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

/// Notes of two projects, committed and pushed, with the code repo linked to the first.
fn two_projects() -> Fixture {
    let f = fixture();
    let config = f.config.to_str().unwrap();
    let args = "thoughts init --yes --force --directory myproj --config-file";
    let args: Vec<_> = args.split(' ').chain([config]).collect();
    let out = run_in(&f.profile, &f.code, &args);
    assert!(out.status.success(), "{}", stderr(&out));
    for project in ["myproj", "otherproj"] {
        let shared = f.thoughts.join("repos").join(project).join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        for name in ["a.md", "b.md"] {
            std::fs::write(shared.join(name), format!("{project} {name}\n")).unwrap();
        }
    }
    let out = f.sync();
    assert!(out.status.success(), "{}", stderr(&out));
    f
}

/// The desktop app may show only the first line.
fn assert_stop_is_clear(message: &str, folder: &str) {
    assert_stop_says(message, folder, "nothing was committed");
}

fn assert_stop_says(message: &str, folder: &str, what: &str) {
    let message = message.replace('\\', "/");
    let first = message.lines().next().unwrap();
    assert!(first.starts_with("Error: "), "{message}");
    assert!(first.contains(folder), "{folder}: {message}");
    assert!(first.contains(what), "{message}");
}

fn tracked(f: &Fixture, dir: &Path) -> String {
    let args = ["ls-tree", "-r", "--name-only", "main"];
    git(&f.profile, dir, &args)
}

#[cfg(unix)]
#[test]
fn notes_that_cannot_be_read_are_never_committed_as_deleted() {
    use std::os::unix::fs::PermissionsExt;
    let mut lost = Vec::new();
    for (closed, mode) in [
        ("repos/myproj", 0o000),
        ("repos/otherproj", 0o000),
        ("repos/otherproj/shared", 0o000),
        // Can be entered but not listed, so asking for one note by name still works.
        ("repos/otherproj/shared", 0o311),
        ("repos", 0o000),
    ] {
        let f = two_projects();
        f.note("new.md", "new\n");
        let folder = f.thoughts.join(closed);
        let chmod =
            |mode| std::fs::set_permissions(&folder, PermissionsExt::from_mode(mode)).unwrap();
        let head = f.head(&f.thoughts);
        let index = std::fs::read(f.thoughts.join(".git").join("index")).unwrap();

        chmod(mode);
        let readable = std::fs::read_dir(&folder).is_ok();
        let out = f.sync();
        chmod(0o755);
        if readable {
            return; // Root reads everything.
        }

        if out.status.success() || f.head(&f.remote) != head {
            lost.push(format!("{closed} {mode:o}"));
            continue;
        }
        assert_stop_is_clear(&stderr(&out), closed);
        assert_eq!(f.head(&f.thoughts), head, "{closed}");
        assert_eq!(f.head(&f.remote), head, "{closed}");
        assert_eq!(
            std::fs::read(f.thoughts.join(".git").join("index")).unwrap(),
            index,
            "{closed}"
        );

        let out = f.sync();
        assert!(out.status.success(), "{}", stderr(&out));
        assert_eq!(tracked(&f, &f.remote).matches("proj/shared").count(), 4);
    }
    assert!(lost.is_empty(), "committed as deleted: {lost:?}");
}

#[test]
fn notes_that_were_really_deleted_moved_or_replaced_still_sync() {
    let f = two_projects();
    let shared = f.thoughts.join("repos/myproj/shared");
    std::fs::rename(f.thoughts.join("repos/otherproj"), f.profile.join("aside")).unwrap();
    std::fs::rename(shared.join("a.md"), shared.join("A.md")).unwrap();
    // A note can become a folder, too.
    std::fs::rename(shared.join("b.md"), f.profile.join("b.md")).unwrap();
    std::fs::create_dir(shared.join("b.md")).unwrap();
    std::fs::write(shared.join("b.md").join("part.md"), "part\n").unwrap();

    let out = f.sync();

    assert!(out.status.success(), "{}", stderr(&out));
    let names = tracked(&f, &f.remote);
    assert!(!names.contains("otherproj"), "{names}");
    assert!(names.contains("b.md/part.md"), "{names}");
    assert!(names.to_lowercase().contains("shared/a.md"), "{names}");
}

/// Git would keep only the link, and everyone else would lose the notes behind it.
#[cfg(unix)]
#[test]
fn a_folder_of_notes_that_became_a_link_stops_the_sync_and_one_note_does_not() {
    let f = two_projects();
    let note = f.thoughts.join("repos/myproj/shared/a.md");
    std::fs::rename(&note, f.profile.join("a.md")).unwrap();
    std::os::unix::fs::symlink(f.profile.join("a.md"), &note).unwrap();
    let out = f.sync();
    assert!(out.status.success(), "{}", stderr(&out));

    for folder in ["repos/otherproj/shared", "repos"] {
        let head = f.head(&f.remote);
        let moved = f.thoughts.join(folder);
        let aside = f.profile.join("aside");
        std::fs::rename(&moved, &aside).unwrap();
        std::os::unix::fs::symlink(&aside, &moved).unwrap();

        let out = f.sync();

        assert!(!out.status.success(), "{folder}: sync went on");
        assert_stop_is_clear(&stderr(&out), folder);
        assert_eq!(f.head(&f.remote), head);
        std::fs::remove_file(&moved).unwrap();
        std::fs::rename(&aside, &moved).unwrap();
    }
}

#[test]
fn notes_a_sparse_checkout_leaves_out_are_not_committed_as_deleted() {
    let f = two_projects();
    // Microsoft's Git turns this on, and libgit2 can't read it.
    git(
        &f.profile,
        &f.thoughts,
        &["config", "index.sparse", "false"],
    );
    let args = ["sparse-checkout", "set", "repos/myproj"];
    git(&f.profile, &f.thoughts, &args);
    assert!(!f.thoughts.join("repos/otherproj").exists());
    f.note("repos/myproj/shared/new.md", "new\n");

    for _ in 0..2 {
        let out = f.sync();
        assert!(out.status.success(), "{}", stderr(&out));
    }

    let names = tracked(&f, &f.remote);
    assert!(names.contains("repos/otherproj/shared/a.md"), "{names}");
    assert!(names.contains("repos/myproj/shared/new.md"), "{names}");
    let commits = git(&f.profile, &f.thoughts, &["log", "--format=%s"]);
    assert_eq!(commits.matches("Sync thoughts").count(), 2, "{commits}");
}

#[test]
fn notes_missing_because_their_folder_is_gone_are_not_committed_as_deleted() {
    let mut lost = Vec::new();
    for own_notes in [true, false] {
        for remove in ["repos", "repos/myproj"] {
            if !own_notes && remove != "repos" {
                continue; // Nothing of this project is tracked, so nothing can be lost.
            }
            let f = two_projects();
            if !own_notes {
                for name in ["a.md", "b.md"] {
                    std::fs::remove_file(f.thoughts.join("repos/myproj/shared").join(name))
                        .unwrap();
                }
                assert!(f.sync().status.success());
            }
            let head = f.head(&f.thoughts);
            let folder = f.thoughts.join(remove);
            let aside = f.profile.join("aside");
            std::fs::rename(&folder, &aside).unwrap();
            if remove == "repos" {
                std::fs::create_dir(&folder).unwrap();
            }

            let out = f.sync();
            if out.status.success() || f.head(&f.remote) != head {
                lost.push((remove, own_notes));
                continue;
            }
            let message = stderr(&out);
            assert_stop_is_clear(&message, remove);
            for part in ["restore -- ", "uninit"] {
                assert!(message.contains(part), "{part}: {message}");
            }

            if remove == "repos" {
                std::fs::remove_dir(&folder).unwrap();
            }
            std::fs::rename(&aside, &folder).unwrap();
            assert!(f.sync().status.success());
            assert_eq!(tracked(&f, &f.remote), tracked(&f, &f.thoughts));
            assert_eq!(f.head(&f.remote), head);
        }
    }
    assert!(lost.is_empty(), "committed as deleted: {lost:?}");
}

#[test]
fn deleting_every_note_in_the_linked_folder_still_syncs() {
    let f = two_projects();
    for name in ["a.md", "b.md"] {
        std::fs::remove_file(f.thoughts.join("repos/myproj/shared").join(name)).unwrap();
    }

    let out = f.sync();

    assert!(out.status.success(), "{}", stderr(&out));
    let names = tracked(&f, &f.remote);
    assert!(!names.contains("myproj"), "{names}");
    assert!(names.contains("otherproj"), "{names}");
}

/// Git removes the emptied folder, which looks the same as one that went missing.
#[test]
fn a_project_someone_else_emptied_does_not_block_later_syncs() {
    let f = two_projects();
    let other = f.profile.join("other");
    f.commit_on_remote("theirs.md", "theirs\n");
    let args = ["rm", "--quiet", "-r", "repos/myproj"];
    git(&f.profile, &other, &args);
    git(&f.profile, &other, &["commit", "--quiet", "-m", "emptied"]);
    git(&f.profile, &other, &["push", "--quiet"]);
    let out = f.sync();
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(!f.thoughts.join("repos/myproj/shared").exists());

    f.note("later.md", "later\n");
    std::fs::remove_file(f.thoughts.join("repos/otherproj/shared/a.md")).unwrap();
    let out = f.sync();

    assert!(out.status.success(), "{}", stderr(&out));
    let names = tracked(&f, &f.remote);
    assert!(names.contains("later.md"), "{names}");
    assert!(!names.contains("otherproj/shared/a.md"), "{names}");

    // Git dropped the emptied folder, so its link leads nowhere until init makes it again.
    let message = stderr(&out);
    assert!(message.contains("is out of date"), "{message}");
    let command = printed(&message, "hyprlayer");
    assert_eq!(command, "hyprlayer thoughts init", "{message}");
    let args = "thoughts init --yes --directory myproj --config-file";
    let args: Vec<_> = args
        .split(' ')
        .chain([f.config.to_str().unwrap()])
        .collect();
    let out = run_in(&f.profile, &f.code, &args);
    assert!(out.status.success(), "{}", stderr(&out));
    f.note("repos/myproj/shared/back.md", "back\n");
    let out = f.sync();
    assert!(!stderr(&out).contains("out of date"), "{}", stderr(&out));
    assert!(f.code.join("thoughts/searchable/shared/back.md").exists());
}

/// Empty folders made by init would make the missing notes look deleted on purpose.
#[test]
fn init_does_not_put_empty_folders_where_notes_went_missing() {
    let mut lost = Vec::new();
    for (remove, project, force) in [
        ("repos", "myproj", false),
        ("repos/myproj", "myproj", false),
        ("repos/myproj", "myproj", true),
        ("repos", "brand-new", true),
    ] {
        let f = two_projects();
        let head = f.head(&f.remote);
        let folder = f.thoughts.join(remove);
        std::fs::rename(&folder, f.profile.join("aside")).unwrap();
        if remove == "repos" {
            std::fs::create_dir(&folder).unwrap();
        }

        let mut args = vec!["thoughts", "init", "--yes", "--directory", project];
        if force {
            args.push("--force");
        }
        args.extend(["--config-file", f.config.to_str().unwrap()]);
        let out = run_in(&f.profile, &f.code, &args);
        let synced = f.sync();

        if out.status.success() || synced.status.success() || f.head(&f.remote) != head {
            lost.push((remove, project, force));
            continue;
        }
        assert_stop_is_clear(&stderr(&out), remove);
        assert!(!f.thoughts.join("repos").join(project).exists());
    }
    assert!(lost.is_empty(), "{lost:?}");
}

/// The command on a line of its own that starts with `start`.
fn printed(message: &str, start: &str) -> String {
    message
        .lines()
        .filter_map(|line| line.strip_prefix("    "))
        .find(|line| line.starts_with(start))
        .unwrap_or_else(|| panic!("no {start}: {message}"))
        .to_string()
}

/// Runs a command as someone would type it in `cwd`.
fn type_in(f: &Fixture, cwd: &Path, line: &str) {
    #[cfg(unix)]
    let mut shell = Command::new("sh");
    #[cfg(unix)]
    shell.args(["-c", line]);
    #[cfg(windows)]
    let mut shell = Command::new("cmd");
    #[cfg(windows)]
    std::os::windows::process::CommandExt::raw_arg(&mut shell, format!("/C {line}"));
    let out = isolate(&mut shell, &f.profile)
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(out.status.success(), "{line}: {}", stderr(&out));
}

#[test]
fn the_restore_command_for_missing_notes_works_as_printed() {
    for command in ["sync", "init"] {
        let f = fixture();
        let config = std::fs::read_to_string(&f.config).unwrap();
        std::fs::write(&f.config, config.replace("\"repos\"", "\"my notes[1]\"")).unwrap();
        let init = || {
            let config = f.config.to_str().unwrap();
            let args = "thoughts init --yes --force --directory code --config-file";
            let args: Vec<_> = args.split(' ').chain([config]).collect();
            run_in(&f.profile, &f.code, &args)
        };
        let out = init();
        assert!(out.status.success(), "{}", stderr(&out));
        let note = f.thoughts.join("my notes[1]/code/shared/a.md");
        std::fs::write(&note, "note\n").unwrap();
        // Read as a pattern, the missing folder's name matches this file.
        let lookalike = f.thoughts.join("my notes1");
        std::fs::write(&lookalike, "saved\n").unwrap();
        assert!(f.sync().status.success());
        std::fs::rename(f.thoughts.join("my notes[1]"), f.profile.join("aside")).unwrap();
        // Has to survive, because the command names only the missing folder.
        f.note("seed.md", "edited\n");
        std::fs::write(&lookalike, "edited\n").unwrap();

        let out = if command == "sync" { f.sync() } else { init() };
        assert!(!out.status.success(), "{command} went on");
        type_in(&f, &f.thoughts, &printed(&stderr(&out), "git "));

        assert!(note.exists(), "{command}");
        for file in [f.thoughts.join("seed.md"), lookalike] {
            let text = std::fs::read_to_string(&file).unwrap();
            assert_eq!(text, "edited\n", "{command}: {}", file.display());
        }
        let out = f.sync();
        assert!(out.status.success(), "{}", stderr(&out));
    }
}

#[cfg(windows)]
fn make_junction(f: &Fixture, link: &Path, behind: &Path) {
    let link = link.components().collect::<PathBuf>();
    let line = format!("mklink /J \"{}\" \"{}\"", link.display(), behind.display());
    type_in(f, &f.profile, &line);
}

/// Ways this could fail: only new junctions are seen, or only tracked ones; one that was untracked
/// by hand is wiped by the pull; the printed steps reach the files, or don't end the block;
/// libgit2 fails first, when the tracked link or note no longer matches what is on disk.
#[cfg(windows)]
#[test]
fn a_junction_in_the_notes_is_never_committed_and_the_printed_steps_keep_its_files() {
    let shown = "repos/myproj/shared/my ext";
    for state in [
        "new",
        "same target",
        "other target",
        "text file",
        "tracked note",
        "beside a new one",
        "untracked by hand",
    ] {
        let f = two_projects();
        let behind = f.profile.join("behind");
        std::fs::create_dir(&behind).unwrap();
        std::fs::write(behind.join("only.md"), "only copy\n").unwrap();
        let junction = f.thoughts.join("repos\\myproj\\shared\\my ext");
        if state != "same target" && state != "new" {
            // What Git sets without Developer Mode, where libgit2 reads a link as a text file.
            let args = ["config", "core.symlinks", "false"];
            git(&f.profile, &f.thoughts, &args);
        }
        if state != "new" {
            let text = match state {
                "same target" => behind.display().to_string(),
                _ => "/Users/someone/elsewhere".to_string(),
            };
            let file = f.profile.join("text");
            std::fs::write(&file, text).unwrap();
            let args = ["hash-object", "-w", "--no-filters", file.to_str().unwrap()];
            let blob = git(&f.profile, &f.thoughts, &args);
            let mode = if state == "tracked note" {
                "100644"
            } else {
                "120000"
            };
            let entry = format!("{mode},{blob},{shown}");
            let args = ["update-index", "--add", "--cacheinfo", &entry];
            git(&f.profile, &f.thoughts, &args);
            git(&f.profile, &f.thoughts, &["commit", "--quiet", "-m", "old"]);
            git(&f.profile, &f.thoughts, &["push", "--quiet"]);
        }
        if state == "text file" || state == "tracked note" {
            git(&f.profile, &f.thoughts, &["checkout", "--", shown]);
            assert!(junction.symlink_metadata().unwrap().is_file(), "{state}");
            std::fs::remove_file(&junction).unwrap();
        }
        make_junction(&f, &junction, &behind);
        if state == "untracked by hand" {
            let args = ["rm", "--quiet", "--cached", "--", shown];
            git(&f.profile, &f.thoughts, &args);
            f.note(".gitignore", &format!("/{shown}\n"));
        }
        let second = f.thoughts.join("repos\\myproj\\shared\\second");
        if state == "beside a new one" {
            make_junction(&f, &second, &behind);
        }
        // Makes the pull a real rebase, which is what reached the files.
        f.commit_on_remote("theirs.md", "theirs\n");
        let (head, remote) = (f.head(&f.thoughts), f.head(&f.remote));
        let index = std::fs::read(f.thoughts.join(".git").join("index")).unwrap();
        let safe = |step: &str| {
            let text = std::fs::read_to_string(behind.join("only.md")).unwrap_or_default();
            assert_eq!(text, "only copy\n", "{state}: lost by {step}");
        };

        let out = f.sync();
        let message = stderr(&out);
        assert!(!out.status.success(), "{state}: sync went on");
        assert_stop_is_clear(&message, shown);
        assert!(message.contains("Don't run `git stash`"), "{message}");
        assert_eq!(message.contains("already tracks"), state != "new");
        assert_eq!(f.head(&f.thoughts), head, "{state}");
        assert_eq!(f.head(&f.remote), remote, "{state}");
        let after = std::fs::read(f.thoughts.join(".git").join("index")).unwrap();
        assert!(after == index, "{state}: the index changed");
        safe("the stop");

        type_in(&f, &f.profile, &printed(&message, "cmd /c rmdir"));
        assert!(junction.symlink_metadata().is_err(), "{state}");
        safe("the printed command");
        if state == "beside a new one" {
            let out = f.sync();
            let message = stderr(&out);
            assert!(!out.status.success(), "the new junction was committed");
            assert_stop_is_clear(&message, "repos/myproj/shared/second");
            assert!(!message.contains("already tracks"), "{message}");
            type_in(&f, &f.profile, &printed(&message, "cmd /c rmdir"));
        }
        f.commit_on_remote("later.md", "later\n");
        for _ in 0..2 {
            let out = f.sync();
            assert!(out.status.success(), "{state}: {}", stderr(&out));
        }
        safe("later syncs");
        let names = tracked(&f, &f.remote);
        assert!(
            !names.contains("my ext") && !names.contains("second"),
            "{state}: {names}"
        );
    }
}

/// Ways this could fail: only the changed path is looked at, not the folders above it or a junction
/// inside a folder it replaces; a path only the replayed commits touch is missed; the local commit
/// is lost or never pushed; a junction next to an incoming note blocks every sync.
#[cfg(windows)]
#[test]
fn a_pull_never_writes_over_or_through_an_ignored_junction() {
    for state in [
        "link",
        "folder",
        "folder replaced",
        "own commits",
        "next to it",
    ] {
        let f = two_projects();
        // What Git sets without Developer Mode, where it writes a link as a text file.
        let args = ["config", "core.symlinks", "false"];
        git(&f.profile, &f.thoughts, &args);
        let shared = "repos/myproj/shared";
        let shown = match state {
            "folder replaced" => format!("{shared}/box/my ext"),
            _ => format!("{shared}/my ext"),
        };
        f.note(".gitignore", &format!("/{shown}\n"));
        let out = f.sync();
        assert!(out.status.success(), "{state}: {}", stderr(&out));
        f.commit_on_remote("theirs.md", "theirs\n");

        let add_link = |dir: &Path, path: &str| {
            let file = f.profile.join("text");
            std::fs::write(&file, "/Users/someone/elsewhere").unwrap();
            let args = ["hash-object", "-w", "--no-filters", file.to_str().unwrap()];
            let entry = format!("120000,{},{path}", git(&f.profile, dir, &args));
            let args = ["update-index", "--add", "--cacheinfo", &entry];
            git(&f.profile, dir, &args);
            git(&f.profile, dir, &["commit", "--quiet", "-m", "link"]);
        };
        let other = f.profile.join("other");
        match state {
            "link" => add_link(&other, &shown),
            "folder replaced" => add_link(&other, &format!("{shared}/box")),
            "own commits" => {
                add_link(&f.thoughts, &shown);
                let args = ["rm", "--quiet", "--cached", "--", &shown];
                git(&f.profile, &f.thoughts, &args);
                git(&f.profile, &f.thoughts, &["commit", "--quiet", "-m", "-"]);
            }
            _ => {
                let theirs = match state {
                    "folder" => other.join(&shown).join("theirs.md"),
                    _ => other.join(shared).join("next.md"),
                };
                std::fs::create_dir_all(theirs.parent().unwrap()).unwrap();
                std::fs::write(theirs, "theirs\n").unwrap();
                git(&f.profile, &other, &["add", "--all", "--force"]);
                git(&f.profile, &other, &["commit", "--quiet", "-m", state]);
            }
        }
        git(&f.profile, &other, &["push", "--quiet"]);

        let behind = f.profile.join("behind");
        std::fs::create_dir(&behind).unwrap();
        std::fs::write(behind.join("only.md"), "only copy\n").unwrap();
        let junction = f.thoughts.join(&shown);
        std::fs::create_dir_all(junction.parent().unwrap()).unwrap();
        make_junction(&f, &junction, &behind);
        let safe = |step: &str| {
            let text = std::fs::read_to_string(behind.join("only.md")).unwrap_or_default();
            assert_eq!(text, "only copy\n", "{state}: lost by {step}");
            let count = std::fs::read_dir(&behind).unwrap().count();
            assert_eq!(count, 1, "{state}: written through by {step}");
        };
        f.note("mine.md", "mine\n");
        let remote = f.head(&f.remote);

        if state != "next to it" {
            let mut message = String::new();
            let mut heads = Vec::new();
            for _ in 0..2 {
                let out = f.sync();
                message = stderr(&out);
                safe("the stop");
                assert!(!out.status.success(), "{state}: sync went on");
                assert_stop_says(&message, &shown, "nothing was pulled");
                assert!(message.contains("Don't run `git pull`"), "{message}");
                assert_eq!(f.head(&f.remote), remote, "{state}");
                assert!(!f.thoughts.join("theirs.md").exists(), "{state}");
                assert!(tracked(&f, &f.thoughts).contains("mine.md"), "{state}");
                heads.push(f.head(&f.thoughts));
            }
            assert_eq!(heads[0], heads[1], "{state}");
            type_in(&f, &f.profile, &printed(&message, "cmd /c rmdir"));
            assert!(junction.symlink_metadata().is_err(), "{state}");
            safe("the printed command");
        }
        let out = f.sync();
        assert!(out.status.success(), "{state}: {}", stderr(&out));
        safe("the next sync");
        assert_eq!(f.head(&f.thoughts), f.head(&f.remote), "{state}");
        let names = tracked(&f, &f.remote);
        assert!(
            names.contains("mine.md") && names.contains("theirs.md"),
            "{state}: {names}"
        );
        if state == "next to it" {
            assert!(junction.join("only.md").exists(), "the junction is gone");
        }
    }
}

#[test]
fn a_sparse_index_is_explained_and_the_printed_commands_fix_it() {
    let f = two_projects();
    let args = ["sparse-checkout", "set", "--sparse-index", "repos/myproj"];
    git(&f.profile, &f.thoughts, &args);
    f.note("repos/myproj/shared/new.md", "new\n");
    // Another Git command for this deletes ignored files outside the checkout.
    f.note(".git/info/exclude", "ignored.md\n");
    let ignored = f.thoughts.join("repos/otherproj/shared/ignored.md");
    std::fs::create_dir_all(ignored.parent().unwrap()).unwrap();
    std::fs::write(&ignored, "mine\n").unwrap();

    let out = f.sync();
    let message = stderr(&out);
    assert!(!out.status.success(), "sync went on");
    assert_stop_is_clear(&message, "sparse index");
    for start in ["git config", "git update-index"] {
        type_in(&f, &f.thoughts, &printed(&message, start));
    }

    let out = f.sync();
    assert!(out.status.success(), "{}", stderr(&out));
    let names = tracked(&f, &f.remote);
    assert!(names.contains("repos/myproj/shared/new.md"), "{names}");
    assert!(names.contains("repos/otherproj/shared/a.md"), "{names}");
    assert!(ignored.exists());
}
