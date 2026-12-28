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

    // A person's file can have another name too.
    let own = f.profile.join("own.md");
    write(&own, "mine\n");
    let linked = f.thoughts("searchable").join("shared").join("own.md");
    std::fs::create_dir_all(linked.parent().unwrap()).unwrap();
    std::fs::hard_link(&own, &linked).unwrap();
    f.init_ok("one", &["--force"]);
    assert_eq!(read(&linked), "mine\n");
    f.init_ok("two", &["--force"]);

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
    std::fs::remove_file(f.project("code").join("shared").join("plan.md")).unwrap();
    assert!(run_thoughts(&f, &f.code, &["sync"]).status.success());
    assert_eq!(read(&ignore), "drafts/\n");
    assert!(!copy.exists(), "a deleted note is still searchable");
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

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn sync_ok(f: &Fixture) -> Output {
    let out = run_thoughts(f, &f.code, &["sync"]);
    assert!(out.status.success(), "{}", stderr(&out));
    out
}

fn assert_absent(path: &Path) {
    assert!(path.symlink_metadata().is_err(), "{}", path.display());
}

/// Saves the way many editors do, which leaves any hard link holding the old text.
fn save_as_new_file(path: &Path, body: &str) {
    let new = path.with_extension("new");
    write(&new, body);
    std::fs::rename(new, path).unwrap();
}

#[test]
fn uninit_in_a_repo_that_was_never_mapped_keeps_the_persons_files() {
    for with_repo in [false, true] {
        let f = fixture();
        let own = [f.thoughts("ideas.md"), f.thoughts("deep").join("more.md")];
        for file in &own {
            write(file, "mine\n");
        }
        if with_repo {
            git(&f.profile, &f.code.join("thoughts"), &["init", "--quiet"]);
        }

        let out = run_thoughts(&f, &f.code, &["uninit"]);

        assert!(out.status.success(), "{}", stderr(&out));
        for file in &own {
            assert!(file.exists(), "{} was deleted", file.display());
        }
        assert_eq!(f.thoughts(".git").exists(), with_repo);
        for name in ["ideas.md", "deep"] {
            assert!(stdout(&out).contains(name), "{}", stdout(&out));
        }
    }
}

#[test]
fn uninit_removes_what_hyprlayer_made_and_keeps_the_rest() {
    for guarded in [false, true] {
        let f = fixture();
        f.init_ok("code", &[]);
        let notes = write_notes(&f, "code", "sam");
        if guarded {
            add_guard(&f);
        }
        sync_ok(&f);
        save_as_new_file(&notes[1].0, "newer\n");
        let searchable = f.thoughts("searchable");
        let own = [
            f.thoughts("ideas.md"),
            searchable.join("mine.md"),
            searchable.join("shared").join("mine.md"),
        ];
        for file in &own {
            write(file, "mine\n");
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&f.profile, f.thoughts("docs")).unwrap();

        let out = run_thoughts(&f, &f.code, &["uninit"]);

        assert!(out.status.success(), "{}", stderr(&out));
        for file in &own {
            assert!(file.exists(), "{} was deleted", file.display());
            let name = file.strip_prefix(&f.code).unwrap().display().to_string();
            assert!(stdout(&out).contains(&name), "{name}: {}", stdout(&out));
        }
        #[cfg(unix)]
        assert!(f.thoughts("docs").is_symlink(), "a person's link went");
        for name in ["sam", "shared", "global", ".git"] {
            assert_absent(&f.thoughts(name));
        }
        for gone in ["sam", ".ignore"] {
            assert_absent(&searchable.join(gone));
        }
        assert_absent(&searchable.join("shared").join("plan.md"));
        assert_eq!(f.mapping(), serde_json::Value::Null);
        assert_eq!(read(&notes[0].0), notes[0].1);
        assert_eq!(read(&notes[1].0), "newer\n");
    }
}

#[test]
fn sync_keeps_a_persons_files_in_searchable_and_drops_its_own_old_copies() {
    let f = fixture();
    f.init_ok("code", &[]);
    let shared = f.project("code").join("shared");
    for name in ["gone.md", "saved.md", "moved.md"] {
        write(&shared.join(name), &format!("{name} one\n"));
    }
    sync_ok(&f);
    let copies = f.thoughts("searchable").join("shared");
    assert_eq!(read(&copies.join("saved.md")), "saved.md one\n");

    let outside = f.profile.join("outside.md");
    write(&outside, "linked\n");
    std::fs::hard_link(&outside, copies.join("linked.md")).unwrap();
    write(&f.thoughts("searchable").join("mine.md"), "mine\n");
    write(&copies.join("mine.md"), "mine\n");

    std::fs::remove_file(shared.join("gone.md")).unwrap();
    save_as_new_file(&shared.join("saved.md"), "saved.md two\n");
    std::fs::rename(shared.join("moved.md"), shared.join("here.md")).unwrap();
    sync_ok(&f);

    assert_eq!(read(&f.thoughts("searchable").join("mine.md")), "mine\n");
    assert_eq!(read(&copies.join("mine.md")), "mine\n");
    assert_eq!(read(&copies.join("linked.md")), "linked\n");
    assert_eq!(read(&copies.join("saved.md")), "saved.md two\n");
    assert_eq!(read(&copies.join("here.md")), "moved.md one\n");
    assert_absent(&copies.join("gone.md"));
    assert_absent(&copies.join("moved.md"));

    // A note can't take the place of a person's file.
    write(&shared.join("mine.md"), "note\n");
    let out = sync_ok(&f);
    assert_eq!(read(&copies.join("mine.md")), "mine\n");
    assert!(stderr(&out).contains("mine.md"), "{}", stderr(&out));

    // Nor can it be copied through a person's link.
    #[cfg(unix)]
    {
        let own = f.profile.join("own");
        std::fs::create_dir(&own).unwrap();
        write(&shared.join("team").join("n.md"), "team\n");
        std::os::unix::fs::symlink(&own, copies.join("team")).unwrap();
        sync_ok(&f);
        assert!(copies.join("team").is_symlink());
        assert_eq!(std::fs::read_dir(&own).unwrap().count(), 0);
    }
}

#[test]
fn sync_keeps_the_search_copies_when_the_notes_cannot_be_read() {
    let f = fixture();
    f.init_ok("code", &[]);
    write_notes(&f, "code", "sam");
    sync_ok(&f);
    let copy = f.thoughts("searchable").join("shared").join("plan.md");

    std::fs::rename(f.project("code"), f.profile.join("aside")).unwrap();
    let out = run_thoughts(&f, &f.code, &["sync"]);
    assert!(!out.status.success(), "the missing notes were committed");
    assert_eq!(read(&copy), "code shared\n");
    std::fs::rename(f.profile.join("aside"), f.project("code")).unwrap();

    // A link that goes in circles fails like Windows does over ssh: it is there, but can't be followed.
    #[cfg(unix)]
    {
        unlink(&f.thoughts("shared"));
        std::os::unix::fs::symlink("shared", f.thoughts("shared")).unwrap();
        let out = sync_ok(&f);
        assert_eq!(read(&copy), "code shared\n");
        assert!(stderr(&out).contains("Couldn't read"), "{}", stderr(&out));
        assert!(!stderr(&out).contains("thoughts init"), "{}", stderr(&out));
    }
}

/// Going on would commit the notes in that folder as deleted.
#[cfg(unix)]
#[test]
fn sync_stops_before_committing_when_a_notes_folder_cannot_be_read() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture();
    f.init_ok("code", &[]);
    write_notes(&f, "code", "sam");
    sync_ok(&f);
    let shared = f.project("code").join("shared");
    let chmod = |mode| std::fs::set_permissions(&shared, PermissionsExt::from_mode(mode)).unwrap();

    chmod(0o000);
    let readable = std::fs::read_dir(&shared).is_ok();
    let out = run_thoughts(&f, &f.code, &["sync"]);
    chmod(0o755);
    if readable {
        return; // Root reads everything.
    }

    assert!(!out.status.success(), "sync went on");
    let copy = f.thoughts("searchable").join("shared").join("plan.md");
    assert_eq!(read(&copy), "code shared\n");
    let head = ["cat-file", "-e", "HEAD:repos/code/shared/plan.md"];
    git(&f.profile, &f.profile.join("thoughts"), &head);
}

#[cfg(unix)]
#[test]
fn nothing_is_cleared_through_a_linked_thoughts_folder() {
    let f = fixture();
    f.init_ok("code", &[]);
    write_notes(&f, "code", "sam");
    sync_ok(&f);
    let elsewhere = f.profile.join("elsewhere");
    std::fs::rename(f.code.join("thoughts"), &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, f.code.join("thoughts")).unwrap();
    let copy = elsewhere.join("searchable").join("shared").join("plan.md");
    // Without its note in place, a copy that was cleared can't come back.
    std::fs::remove_file(f.project("code").join("shared").join("plan.md")).unwrap();

    let out = sync_ok(&f);
    assert!(copy.exists(), "sync cleared through the link");
    assert!(
        stderr(&out).contains("itself is a link"),
        "{}",
        stderr(&out)
    );

    let out = run_thoughts(&f, &f.code, &["uninit"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(copy.exists(), "uninit cleared through the link");
    assert!(elsewhere.join("shared").is_symlink());
    assert!(f.code.join("thoughts").is_symlink());
    assert!(stdout(&out).contains("thoughts"), "{}", stdout(&out));
}

#[test]
fn a_renamed_repo_is_mapped_again_even_when_its_links_already_work() {
    let mut f = fixture();
    f.init_ok("before", &[]);
    let renamed = f.profile.join("after");
    std::fs::rename(&f.code, &renamed).unwrap();
    f.code = renamed;

    f.init_ok("after", &[]);

    f.assert_linked_to("before");
    let config: serde_json::Value = serde_json::from_str(&read(&f.config)).unwrap();
    let mapped = config["thoughts"]["repoMappings"]
        .as_object()
        .unwrap()
        .iter()
        .find(|(path, _)| Path::new(path).file_name() == f.code.file_name());
    assert_eq!(mapped.expect("still unmapped").1, "before");
}

#[cfg(unix)]
#[test]
fn a_finished_link_left_under_its_temporary_name_does_not_block_a_retry() {
    let f = fixture();
    f.init_ok("code", &[]);
    unlink(&f.thoughts("sam"));
    let left = f.thoughts(".hyprlayer-new-sam");
    std::os::unix::fs::symlink(f.project("code").join("sam"), &left).unwrap();

    f.init_ok("code", &[]);

    f.assert_linked_to("code");
    assert_absent(&left);
    assert!(f.project("code").join("sam").is_dir());
}

/// The longest folder name that is allowed leaves no room for the link's temporary one.
#[cfg(unix)]
#[test]
fn a_refused_init_removes_the_folder_it_made_and_no_other() {
    let f = fixture();
    let config = read(&f.config).replace("\"sam\"", &format!("{:?}", "u".repeat(255)));
    std::fs::write(&f.config, config).unwrap();

    assert!(!f.init("code", &[]).status.success());
    assert_absent(&f.code.join("thoughts"));

    std::fs::create_dir(f.code.join("thoughts")).unwrap();
    assert!(!f.init("code", &[]).status.success());
    assert!(f.code.join("thoughts").is_dir());
}

#[test]
fn force_adds_to_the_gitignore_of_a_notes_folder_and_keeps_its_lines() {
    let f = fixture();
    let config = read(&f.config).replace("~/thoughts", "~/plain");
    std::fs::write(&f.config, config).unwrap();
    let ignore = f.profile.join("plain").join(".gitignore");
    let own = "# mine\r\ndrafts/\r\n*.tmp\r\nsecret.md";
    write(&ignore, own);

    f.init_ok("code", &["--force"]);

    let after = read(&ignore);
    assert!(after.starts_with(own), "{after}");
    let lines: Vec<_> = after.lines().collect();
    for line in ["secret.md", ".DS_Store", "*.tmp", "*.bak"] {
        let count = lines.iter().filter(|found| **found == line).count();
        assert_eq!(count, 1, "{line}: {after}");
    }
    assert!(!after.replace("\r\n", "").contains('\n'), "{after:?}");
}

#[test]
fn files_the_system_dropped_in_keep_the_folder_only_beside_a_persons_file() {
    let names = [".DS_Store", "Thumbs.db", "desktop.ini"];
    for own in [None, Some("ideas.md")] {
        let f = fixture();
        f.init_ok("code", &[]);
        write_notes(&f, "code", "sam");
        sync_ok(&f);
        for name in names {
            write(&f.thoughts(name), "system\n");
            write(&f.thoughts("searchable").join("shared").join(name), "x\n");
        }
        if let Some(own) = own {
            write(&f.thoughts(own), "mine\n");
        }

        let out = run_thoughts(&f, &f.code, &["uninit"]);

        assert!(out.status.success(), "{}", stderr(&out));
        assert_absent(&f.thoughts("searchable"));
        assert_eq!(f.code.join("thoughts").exists(), own.is_some());
        if let Some(own) = own {
            assert_eq!(read(&f.thoughts(own)), "mine\n");
            assert!(f.thoughts(".DS_Store").exists());
        }
    }
}

#[cfg(unix)]
#[test]
fn uninit_keeps_the_guard_while_a_folder_that_stays_cannot_be_checked() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture();
    f.init_ok("code", &[]);
    add_guard(&f);
    let closed = f.thoughts("docs").join("closed");
    std::fs::create_dir_all(&closed).unwrap();
    let chmod = |mode| std::fs::set_permissions(&closed, PermissionsExt::from_mode(mode)).unwrap();

    chmod(0o000);
    let readable = std::fs::read_dir(&closed).is_ok();
    let out = run_thoughts(&f, &f.code, &["uninit"]);
    chmod(0o755);
    if readable {
        return; // Root reads everything.
    }

    assert!(out.status.success(), "{}", stderr(&out));
    assert!(f.thoughts(".git").join("index.lock").exists());
    assert_absent(&f.thoughts("shared"));

    let out = run_thoughts(&f, &f.code, &["uninit"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_absent(&f.thoughts(".git"));
}

#[cfg(windows)]
#[test]
fn uninit_keeps_the_guard_while_a_junction_is_deeper_down() {
    let f = fixture();
    f.init_ok("code", &[]);
    add_guard(&f);
    let own = f.profile.join("own");
    write(&own.join("mine.md"), "mine\n");
    let link = f.thoughts("docs").join("notes");
    std::fs::create_dir_all(f.thoughts("docs")).unwrap();
    let made = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .args([&link, &own])
        .output()
        .unwrap();
    assert!(made.status.success(), "{}", stderr(&made));

    let out = run_thoughts(&f, &f.code, &["uninit"]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert!(f.thoughts(".git").join("index.lock").exists());
    assert_eq!(read(&link.join("mine.md")), "mine\n");
}

#[test]
fn a_file_that_matches_another_projects_old_note_is_the_persons() {
    let f = fixture();
    f.init_ok("one", &[]);
    let other = f.project("two").join("shared").join("todo.md");
    write(&other, "todo\n");
    let note = f.project("one").join("shared").join("plan.md");
    write(&note, "plan\n");
    sync_ok(&f);

    let shared = f.thoughts("searchable").join("shared");
    let own = shared.join("todo.md");
    write(&own, "todo\n");
    sync_ok(&f);
    assert_eq!(read(&own), "todo\n");

    // A copy that lost its note is still known by the project it came from.
    save_as_new_file(&note, "newer\n");
    f.init_ok("three", &["--force"]);
    assert_absent(&shared.join("plan.md"));
    assert_eq!(read(&own), "todo\n");

    let out = run_thoughts(&f, &f.code, &["uninit"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(read(&own), "todo\n");
}

/// Each link once made the only copy of a file look like a note.
#[cfg(unix)]
#[test]
fn a_persons_link_never_makes_their_file_in_searchable_a_copy() {
    use std::os::unix::fs::symlink;
    let mut lost = Vec::new();
    for mapped in [true, false] {
        for command in ["sync", "uninit"] {
            let f = fixture();
            if mapped {
                f.init_ok("code", &[]);
                write_notes(&f, "code", "sam");
            }
            let personal = f.thoughts("searchable").join("personal");
            let own = [
                personal.join("folder.md"),
                f.thoughts("searchable").join("file.md"),
                f.thoughts("searchable").join("hard.md"),
            ];
            write(&own[0], "mine\n");
            write(&own[1], "mine\n");
            symlink("searchable/personal", f.thoughts("my-shortcut")).unwrap();
            symlink("searchable/file.md", f.thoughts("file.md")).unwrap();
            let elsewhere = f.profile.join("elsewhere");
            write(&elsewhere.join("hard.md"), "mine\n");
            std::fs::hard_link(elsewhere.join("hard.md"), &own[2]).unwrap();
            symlink(&elsewhere, f.thoughts("docs")).unwrap();

            let out = run_thoughts(&f, &f.code, &[command]);

            assert!(out.status.success(), "{}", stderr(&out));
            for file in own.iter().filter(|file| !file.exists()) {
                let name = file.file_name().unwrap().to_string_lossy().into_owned();
                lost.push((command, mapped, name));
            }
        }
    }
    assert!(lost.is_empty(), "{lost:#?}");
}

/// Leaves `f` as a second computer: a fresh clone of the notes, a new code repo and a new config.
fn move_to_second_computer(f: &Fixture, config: &str) {
    for name in ["thoughts", "code"] {
        let old = f.profile.join(format!("first-{name}"));
        std::fs::rename(f.profile.join(name), old).unwrap();
    }
    let args = ["clone", "--quiet", "first-thoughts", "thoughts"];
    git(&f.profile, &f.profile, &args);
    git(&f.profile, &f.profile, &["init", "--quiet", "code"]);
    std::fs::write(&f.config, config).unwrap();
}

/// Ways this could fail: a clone is refused because Git left out the other folder, whoever wrote
/// the notes and whatever the folders are called; a code repo with a folder of the same name is
/// taken over; empty folders appear where Git tracks notes, so the next sync deletes them.
#[test]
fn a_clone_of_the_notes_is_accepted_when_git_left_out_an_empty_folder() {
    for (repos, global, note) in [
        ("repos", "global", "repos/app/shared/plan.md"),
        ("repos", "global", "repos/other/alice/plan.md"),
        ("repos", "global", "global/shared/plan.md"),
        ("projects", "everyone", "projects/app/shared/plan.md"),
        ("projects", "everyone", "everyone/shared/plan.md"),
    ] {
        let f = fixture();
        let config = read(&f.config)
            .replace("\"repos\"", &format!("\"{repos}\""))
            .replace("\"global\"", &format!("\"{global}\""));
        std::fs::write(&f.config, &config).unwrap();
        f.init_ok("app", &[]);
        write(&f.profile.join("thoughts").join(note), "plan\n");
        sync_ok(&f);
        move_to_second_computer(&f, &config);
        let clone = f.profile.join("thoughts");
        assert!(!(clone.join(repos).exists() && clone.join(global).exists()));

        let out = f.init("app", &[]);
        assert!(out.status.success(), "{note}: {}", stderr(&out));
        assert!(clone.join(repos).join("app").join("shared").is_dir());
        assert!(clone.join(global).join("shared").is_dir());
        let out = sync_ok(&f);
        assert!(!stderr(&out).contains("out of date"), "{}", stderr(&out));
        assert_eq!(read(&clone.join(note)).trim_end(), "plan");
    }
}

#[test]
fn a_clone_missing_a_folder_of_tracked_notes_is_refused() {
    for (gone, project) in [("repos", "app"), ("repos", "new"), ("global", "app")] {
        let f = fixture();
        let config = read(&f.config);
        f.init_ok("app", &[]);
        for note in ["repos/app/shared/plan.md", "global/shared/plan.md"] {
            write(&f.profile.join("thoughts").join(note), "plan\n");
        }
        sync_ok(&f);
        move_to_second_computer(&f, &config);
        let folder = f.profile.join("thoughts").join(gone);
        std::fs::rename(&folder, f.profile.join("aside")).unwrap();

        let out = f.init(project, &[]);
        assert!(!out.status.success(), "{gone}, {project}: init went on");
        assert!(stderr(&out).contains("are missing"), "{}", stderr(&out));
        assert!(!folder.exists(), "{gone}, {project}");
    }
}

#[test]
fn a_code_repo_with_a_folder_of_the_same_name_is_refused() {
    for files in [
        ["src/main.rs", "repos/web/shared/api.ts"],
        ["README.md", "repos/web/shared/api.ts"],
        ["README.md", "global/shared/main.tf"],
    ] {
        let f = fixture();
        let repo = f.profile.join("thoughts");
        for file in files {
            write(&repo.join(file), "code\n");
        }
        git(&f.profile, &repo, &["add", "--all"]);
        git(&f.profile, &repo, &["commit", "--quiet", "-m", "Add code"]);

        let out = f.init("app", &[]);
        assert!(!out.status.success(), "{files:?}: init went on");
        assert!(stderr(&out).contains("doesn't look like"), "{files:?}");
        assert!(!(repo.join("repos").exists() && repo.join("global").exists()));
    }
}
