//! `thoughts init` decides from what `thoughts/` holds: it finishes a half-made
//! setup, and never touches a real file or folder it didn't make.

mod common;
use common::*;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

struct Fixture {
    _dir: tempfile::TempDir,
    profile: PathBuf,
    code: PathBuf,
    config: PathBuf,
}

fn git(profile: &Path, cwd: &Path, args: &[&str]) {
    let out = isolate(&mut Command::new("git"), profile)
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", stderr(&out));
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A code repo that was never set up, and an empty thoughts repo to link it to.
fn fixture() -> Fixture {
    let (dir, profile) = isolated_dirs();
    std::fs::write(
        profile.join(".gitconfig"),
        "[user]\n\tname = sandbox\n\temail = sandbox@example.com\n",
    )
    .unwrap();
    git(&profile, &profile, &["init", "--quiet", "thoughts"]);
    git(&profile, &profile, &["init", "--quiet", "code"]);

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let config = serde_json::json!({
        "version": 4,
        "lastAgentCheck": now,
        "agentsPinnedVersion": "9.9.9",
        "disableUpdateCheck": true,
        "thoughts": { "user": "sam", "backend": { "kind": "git",
            "thoughtsRepo": "~/thoughts", "reposDir": "repos", "globalDir": "global" } },
        "telemetry": { "mode": "off", "installationId": "deadbeef-dead-beef-dead-beefdeadbeef",
            "deviceSalt": "00000000000000000000000000000000", "apiKeySource": "default",
            "lastFlush": 0, "lastConfigRefresh": 0, "lastEnrollmentCheck": now }
    });
    let config_path = profile.join("config.json");
    std::fs::write(&config_path, config.to_string()).unwrap();
    let code = profile.join("code");
    Fixture {
        _dir: dir,
        profile,
        code,
        config: config_path,
    }
}

impl Fixture {
    fn init(&self, directory: &str, extra: &[&str]) -> Output {
        let mut args = vec!["thoughts", "init", "--yes", "--directory", directory];
        args.extend_from_slice(extra);
        args.extend_from_slice(&["--config-file", self.config.to_str().unwrap()]);
        run_in(&self.profile, &self.code, &args)
    }

    fn init_ok(&self, directory: &str, extra: &[&str]) {
        let out = self.init(directory, extra);
        assert!(out.status.success(), "{}", stderr(&out));
    }

    fn thoughts(&self, name: &str) -> PathBuf {
        self.code.join("thoughts").join(name)
    }

    fn project(&self, name: &str) -> PathBuf {
        self.profile.join("thoughts").join("repos").join(name)
    }

    fn mapping(&self) -> serde_json::Value {
        let raw = std::fs::read_to_string(&self.config).unwrap();
        let config: serde_json::Value = serde_json::from_str(&raw).unwrap();
        config["thoughts"]["repoMappings"]
            .as_object()
            .and_then(|mappings| mappings.values().next().cloned())
            .unwrap_or_default()
    }

    fn assert_linked_to(&self, project: &str) {
        self.assert_user_linked_to("sam", project);
    }

    fn assert_user_linked_to(&self, user: &str, project: &str) {
        let global = self.profile.join("thoughts").join("global");
        for (name, target) in [
            (user, self.project(project).join(user)),
            ("shared", self.project(project).join("shared")),
            ("global", global),
        ] {
            let link = self.thoughts(name);
            assert!(
                link.symlink_metadata()
                    .is_ok_and(|metadata| metadata.is_symlink()),
                "{} is not a link",
                link.display()
            );
            assert_eq!(
                link.canonicalize().unwrap(),
                target.canonicalize().unwrap(),
                "{name}"
            );
        }
    }
}

fn unlink(link: &Path) {
    #[cfg(windows)]
    std::fs::remove_dir(link).unwrap();
    #[cfg(not(windows))]
    std::fs::remove_file(link).unwrap();
}

fn write(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

#[test]
fn a_half_made_thoughts_folder_is_finished_and_searchable_is_kept() {
    let f = fixture();
    let indexed = f.thoughts("searchable").join("shared").join("note.md");
    write(&indexed, "indexed\n");

    f.init_ok("code", &[]);

    f.assert_linked_to("code");
    assert_eq!(read(&indexed), "indexed\n");
    assert_eq!(f.mapping(), "code");
}

#[test]
fn an_empty_thoughts_folder_left_by_a_failed_init_is_linked_to_the_folder_asked_for() {
    let f = fixture();
    f.init_ok("first", &[]);
    for name in ["sam", "shared", "global"] {
        unlink(&f.thoughts(name));
    }

    f.init_ok("second", &[]);

    f.assert_linked_to("second");
    assert_eq!(f.mapping(), "second");
}

#[test]
fn a_missing_link_is_remade_in_the_project_the_repo_is_already_mapped_to() {
    let f = fixture();
    f.init_ok("notes", &[]);
    let note = f.project("notes").join("shared").join("plan.md");
    write(&note, "plan\n");
    unlink(&f.thoughts("global"));

    // The app passes the repo's folder name, which isn't what it was mapped to.
    f.init_ok("code", &[]);

    f.assert_linked_to("notes");
    assert_eq!(f.mapping(), "notes");
    assert_eq!(read(&f.thoughts("shared").join("plan.md")), "plan\n");
}

#[test]
fn links_that_disagree_with_the_config_are_replaced_and_their_old_targets_survive() {
    let f = fixture();
    f.init_ok("old", &[]);
    let note = f.project("old").join("shared").join("plan.md");
    write(&note, "plan\n");
    let config = read(&f.config).replace("\"old\"", "\"new\"");
    std::fs::write(&f.config, config).unwrap();

    f.init_ok("new", &[]);

    f.assert_linked_to("new");
    assert_eq!(read(&note), "plan\n");
}

#[test]
fn a_file_the_system_dropped_in_does_not_block_a_retry() {
    let f = fixture();
    f.init_ok("code", &[]);
    unlink(&f.thoughts("global"));
    let dropped = f.thoughts(".DS_Store");
    write(&dropped, "finder\n");

    f.init_ok("code", &[]);

    f.assert_linked_to("code");
    assert_eq!(read(&dropped), "finder\n");
}

#[test]
fn a_link_left_half_made_by_a_crash_does_not_block_a_retry() {
    let f = fixture();
    f.init_ok("code", &[]);
    unlink(&f.thoughts("global"));
    // What an interrupted junction leaves: an empty folder under the temporary name.
    std::fs::create_dir(f.thoughts(".hyprlayer-new-global")).unwrap();

    f.init_ok("code", &[]);

    f.assert_linked_to("code");
    assert!(!f.thoughts(".hyprlayer-new-global").exists());
}

// macOS ACLs can refuse new entries while still allowing removal, so only the create fails.
#[cfg(target_os = "macos")]
#[test]
fn a_link_that_cannot_be_replaced_is_left_working() {
    let f = fixture();
    f.init_ok("old", &[]);
    let config = read(&f.config).replace("\"old\"", "\"new\"");
    std::fs::write(&f.config, config).unwrap();
    let chmod = |flag: &str| {
        let status = Command::new("chmod")
            .args([flag, "everyone deny add_file"])
            .arg(f.code.join("thoughts"))
            .status()
            .unwrap();
        assert!(status.success());
    };

    chmod("+a");
    let out = f.init("new", &[]);
    chmod("-a");

    assert!(
        !out.status.success(),
        "the link was created despite the ACL"
    );
    f.assert_linked_to("old");

    f.init_ok("new", &[]);
    f.assert_linked_to("new");
}

#[test]
fn a_repo_renamed_since_it_was_linked_keeps_its_notes() {
    let mut f = fixture();
    f.init_ok("before", &[]);
    let renamed = f.profile.join("after");
    std::fs::rename(&f.code, &renamed).unwrap();
    f.code = renamed;

    f.init_ok("after", &[]);
    f.assert_linked_to("before");

    unlink(&f.thoughts("global"));
    f.init_ok("after", &[]);
    f.assert_linked_to("before");
}

#[test]
fn a_repo_with_its_own_thoughts_folder_is_left_alone() {
    let f = fixture();
    let own = f.thoughts("ideas.md");
    write(&own, "mine\n");

    f.init_ok("code", &[]);

    assert_eq!(read(&own), "mine\n");
    assert_eq!(
        std::fs::read_dir(f.code.join("thoughts")).unwrap().count(),
        1
    );
}

#[test]
fn force_stops_before_changing_anything_when_the_folder_holds_other_files() {
    let f = fixture();
    let own = f.thoughts("shared").join("mine.md");
    write(&own, "mine\n");
    let config = read(&f.config);

    let out = f.init("code", &["--force"]);

    assert!(!out.status.success(), "force replaced a real folder");
    assert_eq!(read(&own), "mine\n");
    assert_eq!(read(&f.config), config);
    assert!(!f.project("code").exists());
}

#[test]
fn force_moves_the_links_and_keeps_searchable() {
    let f = fixture();
    f.init_ok("one", &[]);
    let indexed = f.thoughts("searchable").join("note.md");
    write(&indexed, "indexed\n");

    f.init_ok("two", &["--force"]);

    f.assert_linked_to("two");
    assert_eq!(f.mapping(), "two");
    assert_eq!(read(&indexed), "indexed\n");
}

/// A note in each folder of a project, and the text each must still hold later.
fn write_notes(f: &Fixture, project: &str, user: &str) -> Vec<(PathBuf, String)> {
    let notes: Vec<_> = [user, "shared"]
        .map(|folder| {
            let note = f.project(project).join(folder).join("plan.md");
            (note, format!("{project} {folder}\n"))
        })
        .into();
    for (note, body) in &notes {
        write(note, body);
    }
    notes
}

fn assert_notes(notes: &[(PathBuf, String)]) {
    for (note, body) in notes {
        assert_eq!(&read(note), body, "{}", note.display());
    }
}

#[test]
fn links_for_an_old_user_and_project_are_removed_and_other_links_stay() {
    let f = fixture();
    f.init_ok("one", &[]);
    let mut notes = write_notes(&f, "one", "sam");
    notes.extend(write_notes(&f, "two", "alex"));
    #[cfg(unix)]
    for (name, target) in [
        ("docs", f.profile.join("docs")),
        ("mine", f.project("one").join("shared")),
    ] {
        std::fs::create_dir_all(&target).unwrap();
        std::os::unix::fs::symlink(&target, f.thoughts(name)).unwrap();
    }
    let config = read(&f.config).replace("\"user\": \"sam\"", "\"user\": \"alex\"");
    std::fs::write(&f.config, config).unwrap();

    f.init_ok("two", &["--force"]);

    f.assert_user_linked_to("alex", "two");
    assert!(
        f.thoughts("sam").symlink_metadata().is_err(),
        "the old user's link is still there"
    );
    #[cfg(unix)]
    for name in ["docs", "mine"] {
        assert!(f.thoughts(name).is_symlink(), "{name} was removed");
    }
    assert_notes(&notes);
}

#[test]
fn search_copies_go_when_the_project_changes_and_stay_when_it_does_not() {
    let f = fixture();
    f.init_ok("one", &[]);
    let mut notes = write_notes(&f, "one", "sam");
    notes.extend(write_notes(&f, "two", "sam"));
    let config = f.config.to_str().unwrap();
    let out = run_in(
        &f.profile,
        &f.code,
        &["thoughts", "sync", "--config-file", config],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let copy = f.thoughts("searchable").join("shared").join("plan.md");
    assert_eq!(read(&copy), "one shared\n");

    unlink(&f.thoughts("global"));
    f.init_ok("one", &[]);
    assert_eq!(read(&copy), "one shared\n");

    let warned = |out: &Output| String::from_utf8_lossy(&out.stdout).contains("old notes");
    let out = f.init("two", &["--force"]);

    f.assert_linked_to("two");
    assert!(!copy.exists(), "the old project's note is still searchable");
    assert!(!warned(&out), "warned with nothing left behind");
    assert_notes(&notes);

    // The only copy of its content, so it has to stay.
    write(&copy, "only copy\n");
    let out = f.init("one", &["--force"]);
    f.assert_linked_to("one");
    assert_eq!(read(&copy), "only copy\n");
    assert!(warned(&out), "kept a file without saying so");
}

/// What the guards look like, as the desktop app would leave them.
fn add_guard(f: &Fixture) {
    let thoughts = f.code.join("thoughts");
    git(&f.profile, &thoughts, &["init", "--quiet"]);
    write(&f.thoughts(".git").join("info").join("exclude"), "*\n");
    write(&f.thoughts(".git").join("index.lock"), "kept\n");
    write(&exclude_file(f), "/thoughts/\n");
}

fn exclude_file(f: &Fixture) -> PathBuf {
    f.code.join(".git").join("info").join("exclude")
}

fn run_thoughts(f: &Fixture, cwd: &Path, args: &[&str]) -> Output {
    let mut all = vec!["thoughts"];
    all.extend_from_slice(args);
    all.extend_from_slice(&["--config-file", f.config.to_str().unwrap()]);
    run_in(&f.profile, cwd, &all)
}

#[test]
fn a_guarded_setup_is_repaired_and_moved_without_losing_its_guard() {
    let f = fixture();
    f.init_ok("one", &[]);
    add_guard(&f);
    write(&f.thoughts("searchable").join(".ignore"), "!*\n");
    unlink(&f.thoughts("global"));

    f.init_ok("one", &[]);
    f.assert_linked_to("one");
    let out = f.init("two", &["--force"]);
    assert!(out.status.success(), "{}", stderr(&out));

    f.assert_linked_to("two");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("old notes"));
    assert_eq!(read(&f.thoughts(".git").join("index.lock")), "kept\n");
    assert_eq!(read(&exclude_file(&f)), "/thoughts/\n");
}

#[test]
fn a_real_repo_in_thoughts_belongs_to_the_person() {
    let f = fixture();
    let thoughts = f.code.join("thoughts");
    std::fs::create_dir(&thoughts).unwrap();
    git(&f.profile, &thoughts, &["init", "--quiet"]);
    git(
        &f.profile,
        &thoughts,
        &["commit", "--quiet", "--allow-empty", "-m", "mine"],
    );

    f.init_ok("code", &[]);

    assert_eq!(std::fs::read_dir(&thoughts).unwrap().count(), 1);
    assert!(!f.init("code", &["--force"]).status.success());
}

#[test]
fn commands_refuse_to_run_from_inside_a_guarded_thoughts_folder() {
    let f = fixture();
    f.init_ok("code", &[]);
    add_guard(&f);
    let inside = f.code.join("thoughts");

    for args in [
        &["init", "--yes", "--directory", "x"][..],
        &["sync"],
        &["uninit", "--force"],
    ] {
        let out = run_thoughts(&f, &inside, args);
        assert!(!out.status.success(), "{args:?} ran");
        assert!(stderr(&out).contains("from inside `thoughts/`"), "{args:?}");
    }
    assert!(!f.thoughts(".git").join("hooks").join("pre-commit").exists());
    assert!(!inside.join("thoughts").exists());
    f.assert_linked_to("code");
}

#[test]
fn uninit_removes_the_guard_and_leaves_the_notes_and_the_exclude_line() {
    let f = fixture();
    f.init_ok("code", &[]);
    let notes = write_notes(&f, "code", "sam");
    add_guard(&f);

    let out = run_thoughts(&f, &f.code, &["uninit"]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert!(String::from_utf8_lossy(&out.stdout).contains("info/exclude"));
    assert!(!f.code.join("thoughts").exists());
    assert_eq!(read(&exclude_file(&f)), "/thoughts/\n");
    assert_notes(&notes);
}

#[test]
fn sync_keeps_a_guarded_searchable_open_to_ripgrep_and_the_persons_own_ignore_file() {
    let f = fixture();
    f.init_ok("code", &[]);
    write_notes(&f, "code", "sam");
    add_guard(&f);
    let ignore = f.thoughts("searchable").join(".ignore");
    let copy = f.thoughts("searchable").join("shared").join("plan.md");

    assert!(run_thoughts(&f, &f.code, &["sync"]).status.success());
    assert_eq!(read(&ignore), "!*\n");
    assert!(copy.exists());

    write(&ignore, "drafts/\n");
    write(&f.thoughts("searchable").join("stale.md"), "stale\n");
    assert!(run_thoughts(&f, &f.code, &["sync"]).status.success());
    assert_eq!(read(&ignore), "drafts/\n");
    assert!(copy.exists() && !f.thoughts("searchable").join("stale.md").exists());
}

#[cfg(not(windows))]
#[test]
fn symlinked_notes_get_no_guards() {
    let f = fixture();
    let before = read(&exclude_file(&f));
    f.init_ok("one", &[]);
    write_notes(&f, "one", "sam");
    assert!(run_thoughts(&f, &f.code, &["sync"]).status.success());
    f.init_ok("one", &[]);
    f.init_ok("two", &["--force"]);
    assert!(run_thoughts(&f, &f.code, &["sync"]).status.success());

    let out = run_thoughts(&f, &f.code, &["status"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(!String::from_utf8_lossy(&out.stdout).contains("Warning"));

    assert_eq!(read(&exclude_file(&f)), before);
    assert!(!f.thoughts(".git").exists());
    assert!(!f.thoughts("searchable").join(".ignore").exists());
    assert!(!f.code.join(".git").join("hyprlayer-notes-check").exists());
}

#[cfg(unix)]
#[test]
fn a_linked_searchable_is_unlinked_and_its_target_is_never_opened() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    for guarded in [true, false] {
        let f = fixture();
        f.init_ok("code", &[]);
        write_notes(&f, "code", "sam");
        if guarded {
            add_guard(&f);
        }
        let searchable = f.thoughts("searchable");
        let own = f.profile.join("own").join("mine.md");
        write(&own, "mine\n");
        std::fs::set_permissions(&own, PermissionsExt::from_mode(0o600)).unwrap();
        let assert_untouched = |after: &str| {
            assert!(
                own.exists(),
                "{after} deleted through the link, guarded: {guarded}"
            );
            assert_eq!(read(&own), "mine\n");
            let mode = own.metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{after} changed the file, guarded: {guarded}");
            assert_eq!(std::fs::read_dir(own.parent().unwrap()).unwrap().count(), 1);
        };

        for target in [own.parent().unwrap(), &f.profile.join("gone")] {
            let _ = std::fs::remove_dir_all(&searchable);
            symlink(target, &searchable).unwrap();
            let out = run_thoughts(&f, &f.code, &["sync"]);
            assert_untouched("sync");
            assert!(out.status.success(), "{}", stderr(&out));
            assert!(searchable.symlink_metadata().unwrap().is_dir());
            assert!(searchable.join("shared").join("plan.md").exists());
        }

        std::fs::remove_dir_all(&searchable).unwrap();
        symlink(own.parent().unwrap(), &searchable).unwrap();
        f.init_ok("two", &["--force"]);
        assert_untouched("init");
        assert!(run_thoughts(&f, &f.code, &["uninit"]).status.success());
        assert_untouched("uninit");
        assert!(!f.code.join("thoughts").exists());
    }
}
