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
        let global = self.profile.join("thoughts").join("global");
        for (name, target) in [
            ("sam", self.project(project).join("sam")),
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
