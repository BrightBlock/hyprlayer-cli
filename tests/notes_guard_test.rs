//! Runs the guards for junctioned notes on real repos. Git on Windows sees a junction as a
//! plain folder, so plain folders of notes stand in for junctions here.

mod common;
use common::*;

#[allow(dead_code)]
#[path = "../src/backends/notes_guard.rs"]
mod notes_guard;
#[allow(dead_code)]
#[path = "../src/redact.rs"]
mod redact;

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
    let junctions = if std::env::var_os("GUARD_TEST_EXISTING").is_some() {
        notes_guard::Junctions::Existing
    } else {
        notes_guard::Junctions::New
    };
    if let Err(error) = notes_guard::protect(Path::new(&repo), root.as_deref(), junctions) {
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

    /// Paths go in as their own arguments, because the temp folder's may hold a space.
    fn clone_to(&self, option: &str, from: &str, to: &Path) {
        let out = self
            .command("git", &self.home)
            .args(["clone", "--quiet", option, from])
            .arg(to)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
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
    write(
        &r.code.join(".gitignore"),
        "*\n!thoughts/\n!shared/\n!*.md\n",
    );
    assert!(r.refusal().contains(".gitignore:2:!thoughts/"));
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
    r.clone_to("--depth=1", &url, &r.home.join("shallow"));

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
        let clone = r.home.join(&name);
        r.clone_to(&format!("--filter={filter}"), &url, &clone);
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

const ENCLOSED: &str = "This worktree is inside another Git checkout.\nOnce it is removed, Git there can delete your notes.\n\nPut the worktree outside that folder, or turn on Developer Mode (Settings > System > For developers).\nThen run this again:\n    hyprlayer thoughts init";

impl Repo {
    /// Runs the guard on another checkout; `Some` holds why it was refused.
    fn guard_at(&self, checkout: &Path, existing: bool) -> Option<String> {
        let mut command = self.guard();
        command.env("GUARD_TEST_REPO", checkout);
        if existing {
            command.env("GUARD_TEST_EXISTING", "1");
        }
        let out = command.output().unwrap();
        (!out.status.success()).then(|| stderr(&out))
    }

    fn problems_at(&self, checkout: &Path) -> String {
        let before = snapshot(&self.home);
        let out = self
            .guard()
            .env("GUARD_TEST_REPO", checkout)
            .env("GUARD_TEST_LOOK", "1")
            .output()
            .unwrap();
        assert_eq!(snapshot(&self.home), before, "looking changed a file");
        stderr(&out)
    }

    /// A worktree of `repo` with notes in it.
    fn worktree(&self, repo: &Path, path: &Path) -> PathBuf {
        let out = self
            .command("git", repo)
            .args(["worktree", "add", "--quiet", "--detach"])
            .arg(path)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
        self.add_notes(path);
        path.to_path_buf()
    }

    /// What `git worktree remove` leaves on Windows: the junctions, but neither `.git`.
    fn remove_leaving_notes(&self, repo: &Path, worktree: &Path) {
        let aside = self.home.join("aside");
        std::fs::rename(worktree.join("thoughts"), &aside).unwrap();
        let _ = std::fs::remove_dir_all(aside.join(".git"));
        let out = self
            .command("git", repo)
            .args(["worktree", "remove", "--force"])
            .arg(worktree)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
        std::fs::create_dir_all(worktree).unwrap();
        std::fs::rename(&aside, worktree.join("thoughts")).unwrap();
    }

    fn add_and_reset(&self, checkout: &Path) {
        self.git_in(checkout, "add --all");
        self.git_in(checkout, "reset --quiet --hard");
    }

    fn has_notes(&self, checkout: &Path) -> bool {
        checkout
            .join("thoughts")
            .join("shared")
            .join("n.md")
            .exists()
    }

    /// A second repository with one commit.
    fn other_repo(&self, path: &Path) -> PathBuf {
        std::fs::create_dir_all(path).unwrap();
        self.git_in(path, "init --quiet");
        self.git_in(path, "commit --quiet --allow-empty -m other");
        path.to_path_buf()
    }
}

fn lines_for(exclude: &Path, end: &str) -> Vec<String> {
    let text = std::fs::read_to_string(exclude).unwrap_or_default();
    text.lines()
        .filter(|line| line.ends_with(end))
        .map(str::to_string)
        .collect()
}

#[test]
fn a_worktree_inside_another_checkout_gets_no_new_junction() {
    if git_is_too_old("a_worktree_inside_another_checkout_gets_no_new_junction") {
        return;
    }
    let r = repo();
    let outer = r.other_repo(&r.home.join("outer"));
    let beside = r.worktree(&r.code, &r.home.join("code-b"));
    for worktree in [
        r.worktree(&r.code, &r.code.join("inner").join("b")),
        r.worktree(&r.code, &beside.join("inner")),
        r.worktree(&r.code, &outer.join("inner")),
    ] {
        let before = snapshot(&r.home);
        let message = r.guard_at(&worktree, false).expect("it wasn't refused");
        assert!(message.contains(ENCLOSED), "{message}");
        assert_eq!(snapshot(&r.home), before, "the refusal wrote something");
    }

    // `code-b` only shares the start of its name with `code`.
    assert_eq!(r.guard_at(&beside, false), None);
    let clone = outer.join("clone");
    r.git_in(&r.home, "clone --quiet code outer/clone");
    r.add_notes(&clone);
    assert_eq!(r.guard_at(&clone, false), None);
}

#[test]
fn existing_junctions_in_a_nested_worktree_survive_its_removal() {
    if git_is_too_old("existing_junctions_in_a_nested_worktree_survive_its_removal") {
        return;
    }
    for name in [
        "inner/b",
        "in side/[b]!#",
        "#a/!b *?",
        ".claude/worktrees/x",
    ] {
        // Windows doesn't allow these in a name.
        if cfg!(windows) && name.contains(['*', '?']) {
            continue;
        }
        for guarded in [false, true] {
            let r = repo();
            r.guard_ok();
            let worktree = r.worktree(&r.code, &r.code.join(name));
            if guarded {
                for _ in 0..2 {
                    let warning = r.guard_at(&worktree, true).expect("no warning");
                    assert!(warning.contains(ENCLOSED), "{warning}");
                }
                assert_eq!(read(&worktree.join("thoughts/.git/index.lock")), LOCK);
                assert_eq!(lines_for(&r.exclude(), "/thoughts/").len(), 2, "{name}");
                let looked = r.problems_at(&worktree);
                assert!(
                    looked.contains(ENCLOSED) && !looked.contains("missing"),
                    "{looked}"
                );
            }
            r.remove_leaving_notes(&r.code, &worktree);
            r.add_and_reset(&r.code);
            assert_eq!(
                r.has_notes(&worktree),
                guarded,
                "{name}, guarded: {guarded}"
            );
        }
    }
    let r = repo();
    let worktree = r.worktree(&r.code, &r.code.join("in side").join("[b]!#"));
    r.guard_at(&worktree, true);
    assert!(read(&r.exclude()).contains("\n/in side/\\[b]!#/thoughts/\n"));
}

#[test]
fn a_nested_worktree_gets_a_line_for_every_checkout_around_it_and_for_a_new_place() {
    if git_is_too_old(
        "a_nested_worktree_gets_a_line_for_every_checkout_around_it_and_for_a_new_place",
    ) {
        return;
    }
    // The walk ends at `code`, so the repository around that gets nothing.
    let r = repo();
    r.git("worktree prune");
    r.git_in(&r.home, "init --quiet");
    let middle = r.worktree(&r.code, &r.code.join("a"));
    let inner = r.worktree(&r.code, &middle.join("b"));
    r.guard_at(&inner, true).expect("no warning");
    assert_eq!(
        lines_for(&r.exclude(), "b/thoughts/"),
        ["/b/thoughts/", "/a/b/thoughts/"]
    );
    assert!(lines_for(&r.home.join(".git/info/exclude"), "/thoughts/").is_empty());
    r.remove_leaving_notes(&r.code, &inner);
    let kept = r.home.join("kept");
    std::fs::rename(&inner, &kept).unwrap();
    std::fs::remove_dir_all(middle.join("thoughts")).unwrap();
    r.git("worktree remove --force a");
    std::fs::create_dir_all(&middle).unwrap();
    std::fs::rename(&kept, &inner).unwrap();
    r.add_and_reset(&r.code);
    assert!(r.has_notes(&inner));

    let r = repo();
    let first = r.worktree(&r.code, &r.code.join("first"));
    r.guard_at(&first, true);
    r.git("worktree move first second");
    let second = r.code.join("second");
    assert!(r.problems_at(&second).contains("missing"));
    r.guard_at(&second, true);
    r.remove_leaving_notes(&r.code, &second);
    r.add_and_reset(&r.code);
    assert!(r.has_notes(&second));
}

#[test]
fn a_worktree_inside_a_different_repository_is_excluded_there() {
    if git_is_too_old("a_worktree_inside_a_different_repository_is_excluded_there") {
        return;
    }
    let r = repo();
    let outer = r.other_repo(&r.home.join("outer"));
    let exclude = outer.join(".git").join("info").join("exclude");
    std::fs::write(&exclude, "mine\r\n").unwrap();
    let worktree = r.worktree(&r.code, &outer.join("inner"));
    r.guard_at(&worktree, true).expect("no warning");
    assert_eq!(read(&exclude), "mine\r\n/inner/thoughts/\r\n");
    assert_eq!(lines_for(&r.exclude(), "/thoughts/"), ["/thoughts/"]);
    r.remove_leaving_notes(&r.code, &worktree);
    r.add_and_reset(&outer);
    assert!(r.has_notes(&worktree));
}

#[test]
fn a_bare_repository_is_walked_past_and_an_unreadable_one_is_refused() {
    if git_is_too_old("a_bare_repository_is_walked_past_and_an_unreadable_one_is_refused") {
        return;
    }
    let r = repo();
    let outer = r.other_repo(&r.home.join("outer"));
    let project = |dir: &Path| {
        std::fs::create_dir_all(dir).unwrap();
        r.clone_to("--bare", "code", &dir.join(".bare"));
        write(&dir.join(".git"), "gitdir: ./.bare\n");
        r.worktree(dir, &dir.join("wt"))
    };

    let dir = r.home.join("project");
    let worktree = project(&dir);
    assert_eq!(r.guard_at(&worktree, false), None);
    for command in ["add --all", "reset --hard", "clean -ffdx", "stash -u"] {
        assert!(!r.try_git(&dir, command).status.success(), "{command} ran");
    }
    r.git_in(&dir, "config core.bare false");
    assert!(r.guard_at(&worktree, false).unwrap().contains(ENCLOSED));

    let worktree = project(&outer.join("project"));
    assert!(r.guard_at(&worktree, false).unwrap().contains(ENCLOSED));
    r.git_in(&r.home, "clone --quiet --bare code outer/project.git");
    let bare = outer.join("project.git");
    let worktree = r.worktree(&bare, &bare.join("wt"));
    assert!(r.guard_at(&worktree, false).unwrap().contains(ENCLOSED));

    // A separate git dir hides the main folder from `git worktree list`.
    r.git_in(&r.home, "clone --quiet --separate-git-dir=store code apart");
    let apart = r.home.join("apart");
    let worktree = r.worktree(&apart, &apart.join("wt"));
    assert!(r.guard_at(&worktree, false).unwrap().contains(ENCLOSED));

    let broken = r.home.join("broken");
    let worktree = r.worktree(&r.code, &broken.join("wt"));
    write(&broken.join(".git"), "gitdir: ./gone\n");
    let before = snapshot(&r.home);
    let message = r.guard_at(&worktree, false).expect("it wasn't refused");
    assert!(message.contains("Couldn't tell"), "{message}");
    assert_eq!(snapshot(&r.home), before);
    let warning = r.guard_at(&worktree, true).expect("no warning");
    assert!(warning.contains("Couldn't tell"), "{warning}");
    assert_eq!(read(&worktree.join("thoughts/.git/index.lock")), LOCK);

    // An empty `.git` folder is no repository, and Git looks past it too.
    std::fs::remove_file(broken.join(".git")).unwrap();
    std::fs::create_dir(broken.join(".git")).unwrap();
    assert_eq!(r.guard_at(&worktree, false), None);
}

#[cfg(unix)]
#[test]
fn a_symlinked_path_or_a_ceiling_does_not_hide_the_checkout_around() {
    if git_is_too_old("a_symlinked_path_or_a_ceiling_does_not_hide_the_checkout_around") {
        return;
    }
    let r = repo();
    let worktree = r.worktree(&r.code, &r.code.join("inner").join("b"));
    let link = r.home.join("shortcut");
    std::os::unix::fs::symlink(&worktree, &link).unwrap();
    assert!(r.guard_at(&link, false).unwrap().contains(ENCLOSED));
    let out = r
        .guard()
        .env("GUARD_TEST_REPO", &worktree)
        .env("GIT_CEILING_DIRECTORIES", r.code.canonicalize().unwrap())
        .output()
        .unwrap();
    assert!(stderr(&out).contains(ENCLOSED), "{}", stderr(&out));
}

const RULE_ADVICE: &str = "Remove that rule, put the worktree outside that folder, or turn on Developer Mode (Settings > System > For developers).\nThen run this again:\n    hyprlayer thoughts init";

fn rule_warning(top: &Path) -> String {
    let top = top.canonicalize().unwrap().display().to_string();
    format!(
        "An ignore rule in {} brings this worktree's notes back.\nOnce the worktree is removed, Git there can delete them.\n\n{RULE_ADVICE}",
        top.trim_start_matches(r"\\?\")
    )
}

/// Whether `sync` and `status` blame a rule, checked against what Git really deletes.
fn assert_warned_if_lost(r: &Repo, outer: &Path, worktree: &Path, lost: bool, rules: &str) {
    let warning = r.guard_at(worktree, true).expect("no warning");
    let looked = r.problems_at(worktree);
    for text in [&warning, &looked] {
        assert_eq!(text.contains(&rule_warning(outer)), lost, "{rules}: {text}");
        assert_eq!(text.contains(ENCLOSED), !lost, "{rules}: {text}");
        assert!(!text.contains("missing"), "{rules}: {text}");
    }
    r.remove_leaving_notes(&r.code, worktree);
    r.add_and_reset(outer);
    assert_eq!(r.has_notes(worktree), !lost, "{rules}: Git disagrees");
}

#[test]
fn a_rule_around_a_worktree_that_brings_its_notes_back_is_named() {
    if git_is_too_old("a_rule_around_a_worktree_that_brings_its_notes_back_is_named") {
        return;
    }
    for (rules, lost) in [
        ("!thoughts/\n", true),
        ("!/sub/w/thoughts/\n", true),
        ("*\n!*/\n!*.md\n", true),
        ("*\n!sub/\n!w/\n!thoughts/\n!shared/\n!*.md\n", true),
        ("*.log\n", false),
        ("!*.md\n", false),
        ("!thoughts/**\n", false),
        ("thoughts/\n", false),
    ] {
        for different in [false, true] {
            let r = repo();
            let outer = if different {
                r.other_repo(&r.home.join("outer"))
            } else {
                r.code.clone()
            };
            let worktree = r.worktree(&r.code, &outer.join("sub").join("w"));
            write(&outer.join(".gitignore"), rules);
            assert_warned_if_lost(&r, &outer, &worktree, lost, rules);
        }
    }

    // A folder in between can hold the rule, and odd names must still be asked about.
    for (rules, lost) in [("!thoughts/\n", true), ("*.log\n", false)] {
        let r = repo();
        // Git would read a leading `:(top)` as an instruction; Windows doesn't allow `:` in a name.
        let between = r.code.join(if cfg!(windows) {
            "in side"
        } else {
            ":(top)in side"
        });
        let worktree = r.worktree(&r.code, &between.join("[b]"));
        write(&between.join(".gitignore"), rules);
        assert_warned_if_lost(&r, &r.code, &worktree, lost, "a rule in between");
    }

    // The worktree's own file counts while it's there, and is gone once it's removed.
    let r = repo();
    let worktree = r.worktree(&r.code, &r.code.join("inner").join("b"));
    write(&r.code.join(".gitignore"), "!thoughts/\n");
    write(&worktree.join(".gitignore"), "/thoughts/\n");
    assert_warned_if_lost(&r, &r.code, &worktree, true, "hidden by the worktree");
}

#[test]
fn a_rule_the_worktree_shares_and_a_rule_further_out_are_both_named() {
    if git_is_too_old("a_rule_the_worktree_shares_and_a_rule_further_out_are_both_named") {
        return;
    }
    let r = repo();
    write(&r.code.join(".gitignore"), "!thoughts/\n");
    r.git("add .gitignore");
    r.git("commit --quiet -m rules");
    let worktree = r.worktree(&r.code, &r.code.join("inner").join("b"));
    let warning = r.guard_at(&worktree, true).expect("no warning");
    assert!(warning.contains(".gitignore:1:!thoughts/"), "{warning}");
    assert!(warning.contains(&rule_warning(&r.code)), "{warning}");

    // Only the outermost checkout has the rule here.
    let r = repo();
    let middle = r.worktree(&r.code, &r.code.join("a"));
    let inner = r.worktree(&r.code, &middle.join("b"));
    write(&r.code.join(".gitignore"), "!thoughts/\n");
    let warning = r.guard_at(&inner, true).expect("no warning");
    assert!(warning.contains(&rule_warning(&r.code)), "{warning}");
}

#[test]
fn missing_lines_are_not_blamed_on_a_rule() {
    if git_is_too_old("missing_lines_are_not_blamed_on_a_rule") {
        return;
    }
    let r = repo();
    let worktree = r.worktree(&r.code, &r.code.join("inner").join("b"));
    write(&r.code.join(".gitignore"), "!thoughts/\n");
    let looked = r.problems_at(&worktree);
    assert!(looked.contains("missing"), "{looked}");
    assert!(looked.contains(ENCLOSED), "{looked}");
    assert!(!looked.contains("ignore rule"), "{looked}");
}

#[cfg(unix)]
#[test]
fn rules_that_cannot_be_read_are_not_taken_for_safe_or_blamed() {
    use std::os::unix::fs::PermissionsExt;
    if git_is_too_old("rules_that_cannot_be_read_are_not_taken_for_safe_or_blamed") {
        return;
    }
    let r = repo();
    let worktree = r.worktree(&r.code, &r.code.join("inner").join("b"));
    let rules = r.code.join(".gitignore");
    write(&rules, "*.log\n");
    std::fs::set_permissions(&rules, PermissionsExt::from_mode(0o000)).unwrap();
    if std::fs::read(&rules).is_ok() {
        return; // Root reads everything.
    }
    let warning = r.guard_at(&worktree, true).expect("no warning");
    assert!(warning.contains("Couldn't check"), "{warning}");
    assert!(warning.contains("Put the worktree outside that folder, or turn on Developer Mode"));
    assert!(!warning.contains("An ignore rule in"), "{warning}");
}

#[cfg(unix)]
#[test]
fn different_problems_in_the_checkouts_around_a_worktree_are_all_named() {
    use std::os::unix::fs::PermissionsExt;
    if git_is_too_old("different_problems_in_the_checkouts_around_a_worktree_are_all_named") {
        return;
    }
    let r = repo();
    let middle = r.worktree(&r.code, &r.code.join("a"));
    let inner = r.worktree(&r.code, &middle.join("b"));
    write(&middle.join(".gitignore"), "!thoughts/\n");
    let rules = r.code.join(".gitignore");
    write(&rules, "*.log\n");
    std::fs::set_permissions(&rules, PermissionsExt::from_mode(0o000)).unwrap();
    if std::fs::read(&rules).is_err() {
        let warning = r.guard_at(&inner, true).expect("no warning");
        assert!(warning.contains(&rule_warning(&middle)), "{warning}");
        assert!(warning.contains("Couldn't check"), "{warning}");
    }

    // The walk stops at `broken`, past a checkout it could read.
    let r = repo();
    let broken = r.home.join("broken");
    let middle = r.worktree(&r.code, &broken.join("a"));
    let inner = r.worktree(&r.code, &middle.join("b"));
    write(&broken.join(".git"), "gitdir: ./gone\n");
    let warning = r.guard_at(&inner, true).expect("no warning");
    assert!(warning.contains(ENCLOSED), "{warning}");
    assert!(warning.contains("Couldn't tell"), "{warning}");
    write(&middle.join(".gitignore"), "!thoughts/\n");
    let warning = r.guard_at(&inner, true).expect("no warning");
    assert!(warning.contains(&rule_warning(&middle)), "{warning}");
    assert!(warning.contains("Couldn't tell"), "{warning}");
}

#[test]
fn no_early_refusal_stops_the_lines_around_a_worktree() {
    if git_is_too_old("no_early_refusal_stops_the_lines_around_a_worktree") {
        return;
    }
    type Setup = fn(&Repo, &Path);
    let cases: [(&str, Setup); 4] = [
        ("already tracks", |r, worktree| {
            r.git_in(worktree, "add --force thoughts/shared");
        }),
        ("history here holds", |r, _| {
            r.branch_with("side", "thoughts/x.md")
        }),
        ("An ignore rule in this repository", |_, worktree| {
            write(&worktree.join(".gitignore"), "!thoughts/\n");
        }),
        ("repository of its own", |r, worktree| {
            r.git_in(&worktree.join("thoughts"), "init --quiet");
            r.git_in(&worktree.join("thoughts"), "add shared");
        }),
    ];
    for (reason, setup) in cases {
        let r = repo();
        let worktree = r.worktree(&r.code, &r.home.join("w"));
        setup(&r, &worktree);
        let outer = r.other_repo(&r.home.join("outer"));
        r.git("worktree move ../w ../outer/w");
        let worktree = outer.join("w");
        let exclude = outer.join(".git").join("info").join("exclude");

        let before = snapshot(&r.home);
        r.guard_at(&worktree, false).expect("a new one was allowed");
        assert_eq!(
            snapshot(&r.home),
            before,
            "{reason}: a new one wrote something"
        );

        let warning = r.guard_at(&worktree, true).expect("no warning");
        assert!(warning.contains(reason), "{reason}: {warning}");
        assert!(warning.contains(ENCLOSED), "{reason}: {warning}");
        assert_eq!(lines_for(&exclude, "/w/thoughts/").len(), 1, "{reason}");
        r.remove_leaving_notes(&r.code, &worktree);
        r.add_and_reset(&outer);
        assert!(r.has_notes(&worktree), "{reason}");
    }
}

#[cfg(unix)]
#[test]
fn an_old_git_does_not_stop_the_lines_around_a_worktree() {
    use std::os::unix::fs::PermissionsExt;
    let r = repo();
    let worktree = r.worktree(&r.code, &r.code.join("inner").join("b"));
    let real = r.command("which", &r.home).arg("git").output().unwrap();
    let real = String::from_utf8(real.stdout).unwrap();
    let old = r.home.join("bin").join("git");
    write(
        &old,
        &format!(
            "#!/bin/sh\n[ \"$1\" = --version ] && echo 'git version 2.53.0' && exit\nexec '{}' \"$@\"\n",
            real.trim()
        ),
    );
    std::fs::set_permissions(&old, PermissionsExt::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        old.parent().unwrap().display(),
        std::env::var("PATH").unwrap()
    );
    let run = |existing: bool| {
        let mut command = r.guard();
        command.env("GUARD_TEST_REPO", &worktree).env("PATH", &path);
        if existing {
            command.env("GUARD_TEST_EXISTING", "1");
        }
        let out = command.output().unwrap();
        assert!(!out.status.success());
        stderr(&out)
    };
    assert!(run(false).contains("Update Git"));
    assert!(lines_for(&r.exclude(), "/inner/b/thoughts/").is_empty());
    assert!(run(true).contains("Update Git"));
    assert_eq!(lines_for(&r.exclude(), "/inner/b/thoughts/").len(), 1);
}

#[cfg(unix)]
#[test]
fn a_login_in_what_git_says_is_not_printed() {
    use std::os::unix::fs::PermissionsExt;
    let real = Command::new("which").arg("git").output().unwrap();
    let real = String::from_utf8(real.stdout).unwrap();
    for (fails_on, existing, ours) in [
        ("rev-list", false, "check this repository's history: "),
        ("--show-prefix", false, "check this repository: "),
        ("--is-inside-work-tree", true, " says: "),
        ("--show-toplevel", true, " says: "),
        ("--work-tree=.", true, "ignores this worktree's notes ("),
    ] {
        let r = repo();
        let checkout = if existing {
            r.worktree(&r.code, &r.code.join("nested"))
        } else {
            r.code.clone()
        };
        let bin = r.home.join("bin");
        write(
            &bin.join("git"),
            &format!(
                "#!/bin/sh\n[ \"$1\" = --version ] && echo 'git version 2.54.0' && exit\n\
                 for arg; do if [ \"$arg\" = {fails_on} ]; then\n\
                 echo \"fatal: no 'https://me:ghp_CANARY@github.com/a/b' or https://ghp_CANARY@h.com\" >&2\n\
                 exit 128; fi; done\nexec {} \"$@\"\n",
                real.trim()
            ),
        );
        std::fs::set_permissions(bin.join("git"), PermissionsExt::from_mode(0o755)).unwrap();
        let mut command = r.guard();
        command.env("GUARD_TEST_REPO", &checkout).env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
        );
        if existing {
            command.env("GUARD_TEST_EXISTING", "1");
        }
        let message = stderr(&command.output().unwrap());
        assert!(!message.contains("CANARY"), "{fails_on}: {message}");
        let said = format!("{ours}fatal: no 'https://github.com/a/b' or https://h.com");
        assert!(message.contains(&said), "{fails_on}: {message}");
    }
}
