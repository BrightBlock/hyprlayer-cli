//! Runs the guards for junctioned notes on real repos. Git on Windows sees a junction as a
//! plain folder, so plain folders of notes stand in for junctions here.

mod common;
use common::*;

#[allow(dead_code)]
#[path = "../src/backends/notes_guard.rs"]
mod notes_guard;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const LOCK: &str = "Hyprlayer keeps this file here on purpose. It stops Git from deleting your notes. Please don't remove it.\n";

/// Not a test of its own: the others run it in a child, some of them from a commit hook.
#[test]
fn guard_child() {
    let Some(repo) = std::env::var_os("GUARD_TEST_REPO") else {
        return;
    };
    if std::env::var_os("GUARD_TEST_LOOK").is_some() {
        for problem in notes_guard::problems(Path::new(&repo)) {
            eprintln!("problem: {problem}");
        }
        return;
    }
    let root = std::env::var_os("GUARD_TEST_NOTES").map(PathBuf::from);
    if let Err(error) = notes_guard::protect(Path::new(&repo), root.as_deref()) {
        eprintln!("refused: {error:#}");
        std::process::exit(1);
    }
}

/// The guards refuse Git before 2.54, so tests that need them in place can't run there.
fn git_is_too_old(test: &str) -> bool {
    let out = Command::new("git").arg("--version").output().unwrap();
    let version = String::from_utf8(out.stdout).unwrap();
    let mut parts = version
        .trim()
        .trim_start_matches("git version ")
        .split('.')
        .map(|part| part.parse::<u32>().unwrap());
    let found = (parts.next().unwrap(), parts.next().unwrap());
    if found >= (2, 54) {
        return false;
    }
    // Written directly, because the test harness hides `eprintln!` from a passing test.
    let _ = writeln!(
        std::io::stderr(),
        "skipped {test}: it needs Git 2.54 or later, found {}",
        version.trim()
    );
    true
}

struct Repo {
    _dir: tempfile::TempDir,
    home: PathBuf,
    code: PathBuf,
}

/// A code repo with two commits and three notes under `thoughts/`.
fn repo() -> Repo {
    let (dir, home) = isolated_dirs();
    std::fs::write(
        home.join(".gitconfig"),
        "[user]\n\tname = s\n\temail = s@example.com\n[init]\n\tdefaultBranch = main\n",
    )
    .unwrap();
    let r = Repo {
        _dir: dir,
        code: home.join("code"),
        home,
    };
    r.git_in(&r.home, "init --quiet code");
    for text in ["one", "two"] {
        write(&r.code.join("a.txt"), text);
        r.git("add a.txt");
        r.git("commit --quiet -m work");
    }
    r.add_notes(&r.code);
    r
}

impl Repo {
    fn command(&self, program: impl AsRef<std::ffi::OsStr>, cwd: &Path) -> Command {
        let mut command = Command::new(program);
        isolate(&mut command, &self.home).current_dir(cwd);
        command
    }

    fn try_git(&self, cwd: &Path, args: &str) -> Output {
        self.command("git", cwd)
            .args(args.split(' '))
            .output()
            .unwrap()
    }

    fn git_in(&self, cwd: &Path, args: &str) -> String {
        let out = self.try_git(cwd, args);
        assert!(out.status.success(), "git {args}: {}", stderr(&out));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn git(&self, args: &str) -> String {
        self.git_in(&self.code, args)
    }

    fn guard(&self) -> Command {
        let mut command = self.command(std::env::current_exe().unwrap(), &self.home);
        command
            .args(["--exact", "guard_child", "--nocapture"])
            .env("GUARD_TEST_REPO", &self.code);
        command
    }

    fn guard_ok(&self) {
        let out = self.guard().output().unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
    }

    fn refusal(&self) -> String {
        let out = self.guard().output().unwrap();
        assert!(!out.status.success(), "it wasn't refused");
        stderr(&out)
    }

    /// What `status` would report, having checked that looking changed no file.
    fn problems(&self) -> Vec<String> {
        let before = snapshot(&self.code);
        let out = self.guard().env("GUARD_TEST_LOOK", "1").output().unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
        assert_eq!(snapshot(&self.code), before, "looking changed a file");
        stderr(&out)
            .lines()
            .filter_map(|line| line.strip_prefix("problem: "))
            .map(str::to_string)
            .collect()
    }

    /// Refused for `reason`, with nothing written and every note still there.
    fn assert_refused(&self, reason: &str) {
        let before = std::fs::read(self.exclude()).unwrap_or_default();
        let message = self.refusal();
        assert!(message.contains(reason), "{message}");
        assert!(!self.inside(".git").exists(), "made a guard repo anyway");
        assert_eq!(std::fs::read(self.exclude()).unwrap_or_default(), before);
        self.assert_notes(&self.code, reason);
    }

    fn inside(&self, name: &str) -> PathBuf {
        self.code.join("thoughts").join(name)
    }

    fn exclude(&self) -> PathBuf {
        self.code.join(".git").join("info").join("exclude")
    }

    fn record(&self) -> PathBuf {
        self.code.join(".git").join("hyprlayer-notes-check")
    }

    fn add_notes(&self, checkout: &Path) {
        for folder in ["sam", "shared", "global"] {
            write(&checkout.join("thoughts").join(folder).join("n.md"), folder);
        }
    }

    fn assert_notes(&self, checkout: &Path, after: &str) {
        for folder in ["sam", "shared", "global"] {
            let note = checkout.join("thoughts").join(folder).join("n.md");
            assert_eq!(
                std::fs::read_to_string(&note).unwrap_or_default(),
                folder,
                "lost after {after}"
            );
        }
    }

    fn assert_guarded(&self, checkout: &Path) {
        let guard = checkout.join("thoughts").join(".git");
        assert_eq!(read(&guard.join("info").join("exclude")), "*\n");
        assert_eq!(read(&guard.join("index.lock")), LOCK);
        assert_eq!(read(&self.exclude()).matches("/thoughts/").count(), 1);
    }

    /// Commits `path` on a new branch, then goes back to `main` with the notes in place.
    fn branch_with(&self, branch: &str, path: &str) {
        std::fs::rename(self.code.join("thoughts"), self.home.join("aside")).unwrap();
        self.git(&format!("checkout --quiet -b {branch}"));
        write(&self.code.join(path), "tracked");
        self.git(&format!("add --force {path}"));
        self.git("commit --quiet -m tracked");
        self.git("checkout --quiet main");
        std::fs::rename(self.home.join("aside"), self.code.join("thoughts")).unwrap();
    }
}

fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.push((path.clone(), Vec::new()));
            files.extend(snapshot(&path));
        } else {
            files.push((path.clone(), std::fs::read(&path).unwrap()));
        }
    }
    files.sort();
    files
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn write(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[test]
fn guarded_notes_survive_the_commands_that_delete_unguarded_ones() {
    if git_is_too_old("guarded_notes_survive_the_commands_that_delete_unguarded_ones") {
        return;
    }
    let r = repo();
    r.git("add --all");
    r.git("reset --quiet --hard");
    assert!(
        !r.inside("shared").join("n.md").exists(),
        "the stand-in for a junction doesn't show the loss any more"
    );

    let outside: [&[&str]; 7] = [
        &["add --all", "reset --hard"],
        &[
            "add --all",
            "commit --allow-empty -m x",
            "reset --hard HEAD~1",
        ],
        &["add --all", "commit --allow-empty -m x", "checkout HEAD~1"],
        &["add --force --all", "reset --hard"],
        &["add --force thoughts/shared", "reset --hard"],
        &["stash --all"],
        &["clean -f -d -x"],
    ];
    let inside: [&[&str]; 2] = [
        &["add --force .", "reset --hard"],
        &["add --force .", "commit -m x", "rm -r --quiet ."],
    ];
    for (folder, sequences) in [("", &outside[..]), ("thoughts", &inside[..])] {
        for commands in sequences {
            let r = repo();
            r.guard_ok();
            for command in *commands {
                r.try_git(&r.code.join(folder), command);
            }
            r.assert_notes(&r.code, &format!("{commands:?} in /{folder}"));
        }
    }
}

#[test]
fn the_exclude_line_is_added_once_and_the_rest_of_the_file_is_kept() {
    if git_is_too_old("the_exclude_line_is_added_once_and_the_rest_of_the_file_is_kept") {
        return;
    }
    for (before, after) in [
        (
            "*.log\r\n# mine\r\nbuild",
            "*.log\r\n# mine\r\nbuild\r\n/thoughts/\r\n",
        ),
        ("*.log\n", "*.log\n/thoughts/\n"),
        ("/thoughts/\r\nx\r\n", "/thoughts/\r\nx\r\n"),
    ] {
        let r = repo();
        std::fs::write(r.exclude(), before).unwrap();
        r.guard_ok();
        r.guard_ok();
        assert_eq!(read(&r.exclude()), after);
    }

    let r = repo();
    std::fs::remove_dir_all(r.code.join(".git").join("info")).unwrap();
    r.guard_ok();
    assert_eq!(read(&r.exclude()), "/thoughts/\n");
}

#[test]
fn a_guard_the_app_made_or_a_crash_cut_short_is_finished() {
    if git_is_too_old("a_guard_the_app_made_or_a_crash_cut_short_is_finished") {
        return;
    }
    let ready = |r: &Repo| {
        r.guard_ok();
        r.assert_guarded(&r.code);
        r.assert_notes(&r.code, "finishing the guard");
    };

    let r = repo();
    r.git_in(&r.code.join("thoughts"), "init --quiet");
    ready(&r);

    let r = repo();
    std::fs::create_dir_all(r.inside(".git").join("objects")).unwrap();
    ready(&r);

    std::fs::remove_file(r.inside(".git").join("index.lock")).unwrap();
    ready(&r);

    write(&r.inside(".git").join("index.lock"), "from an older app\n");
    r.guard_ok();
    assert_eq!(
        read(&r.inside(".git").join("index.lock")),
        "from an older app\n"
    );
}

#[test]
fn a_repo_the_person_keeps_in_thoughts_is_left_alone() {
    let r = repo();
    let thoughts = r.code.join("thoughts");
    r.git_in(&thoughts, "init --quiet");
    r.git_in(&thoughts, "add shared");
    let own = read(&r.inside(".git").join("info").join("exclude"));
    let config = std::fs::read(r.exclude()).unwrap();

    for _ in ["staged", "committed"] {
        assert!(r.refusal().contains("repository of its own"));
        assert!(!r.inside(".git").join("index.lock").exists());
        assert_eq!(read(&r.inside(".git").join("info").join("exclude")), own);
        assert_eq!(std::fs::read(r.exclude()).unwrap(), config);
        r.git_in(&thoughts, "commit --quiet --allow-empty -m mine");
    }

    // An unused notes repo looks unfinished, so only its path tells it apart.
    let r = repo();
    r.git_in(&r.code.join("thoughts"), "init --quiet");
    let out = r
        .guard()
        .env("GUARD_TEST_NOTES", r.code.join("thoughts"))
        .output()
        .unwrap();
    assert!(stderr(&out).contains("repository of its own"));
    assert!(!r.inside(".git").join("index.lock").exists());
}

#[test]
fn anything_named_thoughts_in_the_index_or_history_is_refused() {
    if git_is_too_old("anything_named_thoughts_in_the_index_or_history_is_refused") {
        return;
    }
    let r = repo();
    r.git("add thoughts/shared/n.md");
    r.assert_refused("already tracks `thoughts`");

    for path in ["thoughts/shared/x.md", "Thoughts/x.md", "thoughts"] {
        let r = repo();
        r.branch_with("side", path);
        r.assert_refused("`side`");
    }

    // The merge drops the change, so plain history simplification would hide it.
    let r = repo();
    r.branch_with("side", "thoughts/x.md");
    r.git("merge --quiet --strategy ours side -m merged");
    r.git("branch --quiet -D side");
    r.assert_refused("`main`");
}

#[test]
fn an_ignore_rule_that_brings_thoughts_back_is_refused() {
    if git_is_too_old("an_ignore_rule_that_brings_thoughts_back_is_refused") {
        return;
    }
    let r = repo();
    write(&r.code.join(".gitignore"), "*\n!*/\n");
    let message = r.refusal();
    assert!(message.contains(".gitignore:2:!*/"), "{message}");
    assert!(!r.inside(".git").exists());
    r.assert_notes(&r.code, "the refusal");
}

#[cfg(unix)]
#[test]
fn an_old_git_or_a_linked_thoughts_folder_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let r = repo();
    let bin = r.home.join("bin");
    let real = r.command("which", &r.home).arg("git").output().unwrap();
    let real = String::from_utf8(real.stdout).unwrap();
    for (version, refused) in [
        ("2.53.0.windows.1", true),
        ("nonsense", true),
        ("2.54.0.windows.1", false),
        ("3.0.0", false),
    ] {
        write(
            &bin.join("git"),
            &format!(
                "#!/bin/sh\n[ \"$1\" = --version ] && echo 'git version {version}' && exit\nexec {} \"$@\"\n",
                real.trim()
            ),
        );
        std::fs::set_permissions(bin.join("git"), PermissionsExt::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let out = r.guard().env("PATH", path).output().unwrap();
        assert_eq!(
            !out.status.success(),
            refused,
            "{version}: {}",
            stderr(&out)
        );
        assert_eq!(!r.inside(".git").exists(), refused, "{version}");
    }

    let r = repo();
    let elsewhere = r.home.join("elsewhere");
    std::fs::rename(r.code.join("thoughts"), &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, r.code.join("thoughts")).unwrap();
    r.assert_refused("is itself a link");
    assert!(!elsewhere.join(".git").exists());
}

#[test]
fn a_branch_fetched_after_the_guards_is_named() {
    if git_is_too_old("a_branch_fetched_after_the_guards_is_named") {
        return;
    }
    let r = repo();
    r.guard_ok();
    let clean = read(&r.record());

    let other = r.home.join("other");
    r.git_in(&r.home, "clone --quiet code other");
    r.git_in(&other, "checkout --quiet -b theirs");
    write(
        &other.join("thoughts").join("shared").join("n.md"),
        "theirs",
    );
    r.git_in(&other, "add thoughts");
    r.git_in(&other, "commit --quiet -m theirs");
    r.git("remote add origin ../other");
    r.git("fetch --quiet origin");

    let message = r.refusal();
    assert!(message.contains("`origin/theirs`"), "{message}");
    assert!(!message.contains("`main`"), "{message}");
    assert_eq!(read(&r.record()), clean, "recorded as clean");
    r.assert_guarded(&r.code);
    r.assert_notes(&r.code, "the warning");
}

#[test]
fn only_a_whole_record_of_a_clean_check_shortens_the_next_one() {
    if git_is_too_old("only_a_whole_record_of_a_clean_check_shortens_the_next_one") {
        return;
    }
    let r = repo();
    r.guard_ok();
    assert_eq!(read(&r.record()).trim(), r.git("rev-parse main"));

    r.branch_with("side", "thoughts/x.md");
    let side = r.git("rev-parse side");
    std::fs::write(r.record(), format!("{side}\n")).unwrap();
    r.guard_ok(); // Shows the record is really used.

    let gone = "1".repeat(40);
    for broken in [
        String::new(),
        format!("{side}\n{gone}\n"),
        format!("{side}\n{}", &side[..20]),
        format!("{side}\nnot a commit\n"),
    ] {
        std::fs::write(r.record(), &broken).unwrap();
        assert!(r.refusal().contains("`side`"), "trusted {broken:?}");
    }
    std::fs::remove_file(r.record()).unwrap();
    assert!(r.refusal().contains("`side`"));
}

#[test]
fn a_shallow_clone_is_never_recorded_as_clean() {
    if git_is_too_old("a_shallow_clone_is_never_recorded_as_clean") {
        return;
    }
    let r = repo();
    r.branch_with("side", "thoughts/x.md");
    r.git("checkout --quiet side");
    r.git("rm --quiet --cached -r thoughts");
    r.git("commit --quiet -m removed");
    r.git("commit --quiet --allow-empty -m later");
    let url = format!("file://{}", r.code.display());
    r.git_in(&r.home, &format!("clone --quiet --depth 1 {url} shallow"));

    let shallow = Repo {
        code: r.home.join("shallow"),
        home: r.home.clone(),
        _dir: r._dir,
    };
    shallow.add_notes(&shallow.code);
    shallow.guard_ok();
    assert!(!shallow.record().exists());
    shallow.git("fetch --quiet --unshallow");
    assert!(shallow.refusal().contains("history here holds"));
}

#[test]
fn searchable_stays_open_to_ripgrep_and_a_persons_own_ignore_file_is_kept() {
    if git_is_too_old("searchable_stays_open_to_ripgrep_and_a_persons_own_ignore_file_is_kept") {
        return;
    }
    let r = repo();
    write(&r.inside("searchable").join("n.md"), "copy");
    r.guard_ok();
    assert_eq!(read(&r.inside("searchable").join(".ignore")), "!*\n");

    write(&r.inside("searchable").join(".ignore"), "drafts/\n");
    let out = r.guard().output().unwrap();
    assert!(out.status.success());
    assert!(stderr(&out).contains("as it is"));
    assert_eq!(read(&r.inside("searchable").join(".ignore")), "drafts/\n");
}

/// Git points hooks at the committing repo, which the guard's own Git calls must ignore.
#[test]
fn a_commit_hook_guards_the_checkout_it_runs_in() {
    if git_is_too_old("a_commit_hook_guards_the_checkout_it_runs_in") {
        return;
    }
    let r = repo();
    let linked = r.home.join("linked");
    r.git("worktree add --quiet ../linked");
    r.add_notes(&linked);
    let hook = r.code.join(".git").join("hooks").join("post-commit");
    let exe = std::env::current_exe().unwrap();
    write(
        &hook,
        &format!(
            "#!/bin/sh\nenv | grep ^GIT_ > '{home}/hook-env'\nGUARD_TEST_REPO=\"$PWD\" '{exe}' --exact guard_child --nocapture > '{home}/hook-out' 2>&1 || touch '{home}/hook-failed'\n",
            home = r.home.display(),
            exe = exe.display()
        ),
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, PermissionsExt::from_mode(0o755)).unwrap();
    }

    for checkout in [&r.code, &linked] {
        write(&checkout.join("a.txt"), "from the hook");
        r.git_in(checkout, "commit --quiet --all -m hooked");
        assert!(read(&r.home.join("hook-env")).contains("GIT_INDEX_FILE"));
        assert!(
            !r.home.join("hook-failed").exists(),
            "{}",
            read(&r.home.join("hook-out"))
        );
        r.assert_guarded(checkout);
        assert_eq!(r.git_in(checkout, "status --porcelain"), "");
        assert_eq!(r.git_in(checkout, "ls-files"), "a.txt");
        r.assert_notes(checkout, "the hook");
    }
    assert!(read(&r.home.join("hook-env")).contains("GIT_DIR"));
}

#[test]
fn looking_reports_missing_guards_and_risky_branches_without_writing() {
    if git_is_too_old("looking_reports_missing_guards_and_risky_branches_without_writing") {
        return;
    }
    let r = repo();
    let missing = r.problems();
    assert!(
        missing.len() == 1 && missing[0].contains("missing"),
        "{missing:?}"
    );

    r.guard_ok();
    assert_eq!(r.problems(), Vec::<String>::new());

    let lock = r.inside(".git").join("index.lock");
    std::fs::remove_file(&lock).unwrap();
    assert!(r.problems()[0].contains("missing"));
    std::fs::write(&lock, LOCK).unwrap();
    let excluded = read(&r.exclude());
    std::fs::write(r.exclude(), "").unwrap();
    assert!(r.problems()[0].contains("missing"));
    std::fs::write(r.exclude(), excluded).unwrap();

    r.branch_with("side", "thoughts/x.md");
    let risky = r.problems();
    assert!(risky.len() == 1 && risky[0].contains("`side`"), "{risky:?}");
}

#[test]
fn a_partial_clone_is_refused_without_downloading_what_is_missing() {
    if git_is_too_old("a_partial_clone_is_refused_without_downloading_what_is_missing") {
        return;
    }
    let r = repo();
    r.git("config uploadpack.allowFilter true");
    r.git("config uploadpack.allowAnySHA1InWant true");
    let url = format!("file://{}", r.code.display());
    let missing = |clone: &Path| {
        let out = r
            .command("git", clone)
            .env("GIT_NO_LAZY_FETCH", "1")
            .args(["rev-list", "--objects", "--all", "--missing=print"])
            .output()
            .unwrap();
        let listed = String::from_utf8(out.stdout).unwrap();
        listed.lines().filter(|line| line.starts_with('?')).count()
    };

    // Without trees the history can't be read; without blobs it still can.
    for (filter, refused) in [("tree:0", true), ("blob:none", false)] {
        let name = filter.replace(':', "-");
        r.git_in(
            &r.home,
            &format!("clone --quiet --filter={filter} {url} {name}"),
        );
        let clone = r.home.join(&name);
        r.add_notes(&clone);
        let before = missing(&clone);
        assert!(before > 0, "{filter} left nothing out");

        let guard = || {
            let mut command = r.guard();
            command.env("GUARD_TEST_REPO", &clone);
            command.output().unwrap()
        };
        let out = guard();
        assert_eq!(!out.status.success(), refused, "{filter}: {}", stderr(&out));
        assert_eq!(missing(&clone), before, "{filter}: it downloaded objects");
        assert_eq!(clone.join("thoughts").join(".git").exists(), !refused);
        if refused {
            assert!(stderr(&out).contains("partial clone"), "{}", stderr(&out));
            r.git_in(&clone, "fetch --quiet --refetch --no-filter");
            let out = guard();
            assert!(
                out.status.success(),
                "the advice didn't help: {}",
                stderr(&out)
            );
        }
        r.assert_notes(&clone, filter);
    }
}
