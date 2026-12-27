//! Lowers the risk of Git deleting notes through junctions; see `docs/thoughts-on-windows.md`.
//! Depends on no other module here, so `tests/notes_guard_test.rs` can run it on real repos.

use anyhow::{Context, Result, bail};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const EXCLUDE_LINE: &str = "/thoughts/";
/// Older Git deletes through junctions in `worktree remove`.
const OLDEST_SAFE_GIT: (u32, u32) = (2, 54);
/// Any case, because Windows folders ignore it; also matches a plain file or link.
const THOUGHTS_PATHSPEC: &str = ":(top,icase)thoughts";
/// The desktop app writes the same line, so neither replaces the other's.
const LOCK_TEXT: &str = "Hyprlayer keeps this file here on purpose. It stops Git from deleting \
                         your notes. Please don't remove it.\n";
const SEARCH_IGNORE: &str = "!*\n";

/// Git set up for `dir` alone: hooks export variables that would point it at another repo.
pub fn git(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command.current_dir(dir);
    for var in [
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_COMMON_DIR",
        "GIT_DIR",
        "GIT_GLOB_PATHSPECS",
        "GIT_GRAFT_FILE",
        "GIT_ICASE_PATHSPECS",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_LITERAL_PATHSPECS",
        "GIT_NAMESPACE",
        "GIT_NOGLOB_PATHSPECS",
        "GIT_OBJECT_DIRECTORY",
        "GIT_PREFIX",
        "GIT_SHALLOW_FILE",
        "GIT_WORK_TREE",
    ] {
        command.env_remove(var);
    }
    command
}

/// Never downloads: a partial clone would otherwise fetch its missing history one tree at a time.
fn checking_git(dir: &Path) -> Command {
    let mut command = git(dir);
    command.env("GIT_NO_LAZY_FETCH", "1");
    command
}

/// Puts both guards in place, or says why junctions aren't safe in this checkout.
pub fn protect(code_repo: &Path, notes_root: Option<&Path>) -> Result<()> {
    let thoughts_dir = code_repo.join("thoughts");
    if !is_real_dir(&thoughts_dir)? {
        bail!(
            "{} is itself a link, so it can't be protected. Remove that link and run \
             `hyprlayer thoughts init`.",
            thoughts_dir.display()
        );
    }
    let is_notes_repo = notes_root.is_some_and(|root| {
        matches!((fs::canonicalize(root), fs::canonicalize(&thoughts_dir)), (Ok(a), Ok(b)) if a == b)
    });
    let state = guard_state(&thoughts_dir)?;
    if is_notes_repo || state == Guard::SomeoneElses {
        bail!(
            "{} is a Git repository of its own. Move it elsewhere and run \
             `hyprlayer thoughts init`.",
            thoughts_dir.display()
        );
    }
    // Put back first, so a later refusal doesn't leave a guarded checkout weaker.
    if state == Guard::Ready {
        hold_index_lock(&thoughts_dir)?;
        keep_searchable(&thoughts_dir);
    }
    refuse_old_git(code_repo)?;
    refuse_tracked_thoughts(code_repo, Record::Update)?;

    exclude_from_code_repo(code_repo)?;
    refuse_reincluded_thoughts(code_repo)?;
    if state != Guard::Ready {
        make_guard_repo(&thoughts_dir)?;
        hold_index_lock(&thoughts_dir)?;
        keep_searchable(&thoughts_dir);
    }
    Ok(())
}

/// What is wrong with a checkout that has junctions, found without writing anything.
pub fn problems(code_repo: &Path) -> Vec<String> {
    let mut found = Vec::new();
    if !guards_in_place(code_repo).unwrap_or(false) {
        found.push(
            "The files that keep Git away from your notes are missing or incomplete. Run \
             `hyprlayer thoughts sync` to put them back."
                .to_string(),
        );
    }
    let risks = refuse_old_git(code_repo)
        .and_then(|()| refuse_tracked_thoughts(code_repo, Record::ReadOnly))
        .and_then(|()| refuse_reincluded_unless_unguarded(code_repo));
    if let Err(error) = risks {
        found.push(format!("{error:#}"));
    }
    found
}

fn guards_in_place(code_repo: &Path) -> Result<bool> {
    let thoughts_dir = code_repo.join("thoughts");
    Ok(is_real_dir(&thoughts_dir)?
        && guard_state(&thoughts_dir)? == Guard::Ready
        && fs::symlink_metadata(thoughts_dir.join(".git").join("index.lock")).is_ok()
        && has_exclude_line(&fs::read(
            common_git_dir(code_repo)?.join("info").join("exclude"),
        )?))
}

/// Without our exclude line this would only repeat that the guards are missing.
fn refuse_reincluded_unless_unguarded(code_repo: &Path) -> Result<()> {
    let exclude = common_git_dir(code_repo)?.join("info").join("exclude");
    if fs::read(exclude).is_ok_and(|text| has_exclude_line(&text)) {
        refuse_reincluded_thoughts(code_repo)?;
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Record {
    Update,
    ReadOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Guard {
    Missing,
    /// Never used, such as one a crash cut short, so finishing it can't hurt anyone.
    Unfinished,
    Ready,
    SomeoneElses,
}

/// Whether `thoughts/.git` is the guard, finished or not, rather than a person's repo.
pub fn is_guard(thoughts_dir: &Path) -> bool {
    matches!(
        guard_state(thoughts_dir),
        Ok(Guard::Ready | Guard::Unfinished)
    )
}

/// The checkout whose guard repo holds `dir`; Git would take that guard for the code repo.
pub fn checkout_guarding(dir: &Path) -> Option<PathBuf> {
    let nearest = dir
        .ancestors()
        .find(|ancestor| fs::symlink_metadata(ancestor.join(".git")).is_ok())?;
    let checkout = nearest.parent()?;
    let is_thoughts = nearest.file_name()?.eq_ignore_ascii_case("thoughts");
    let in_checkout = fs::symlink_metadata(checkout.join(".git")).is_ok();
    (is_thoughts && in_checkout && is_guard(nearest)).then(|| checkout.to_path_buf())
}

fn guard_state(thoughts_dir: &Path) -> Result<Guard> {
    let git_dir = thoughts_dir.join(".git");
    match fs::symlink_metadata(&git_dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Guard::Missing),
        Err(error) => {
            return Err(error).context(format!("Failed to inspect {}", git_dir.display()));
        }
        Ok(metadata) if !metadata.is_dir() => return Ok(Guard::SomeoneElses),
        Ok(_) => {}
    }
    let excludes_all = fs::read_to_string(git_dir.join("info").join("exclude")).is_ok_and(|text| {
        let mut patterns = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'));
        patterns.next() == Some("*") && patterns.next().is_none()
    });
    let unused = fs::symlink_metadata(git_dir.join("index")).is_err()
        && !holds_files(&git_dir.join("objects"))?;
    Ok(if unused {
        if excludes_all && git_dir.join("HEAD").is_file() {
            Guard::Ready
        } else {
            Guard::Unfinished
        }
    } else if excludes_all && has_no_commits(thoughts_dir) {
        Guard::Ready
    } else {
        Guard::SomeoneElses
    })
}

fn has_no_commits(thoughts_dir: &Path) -> bool {
    checking_git(thoughts_dir)
        .args(["--git-dir=.git", "rev-list", "--all", "-n1"])
        .output()
        .is_ok_and(|output| output.status.success() && output.stdout.is_empty())
}

fn holds_files(dir: &Path) -> Result<bool> {
    let entries = match fs::symlink_metadata(dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
        Ok(metadata) if !metadata.is_dir() => return Ok(true),
        Ok(_) => fs::read_dir(dir)?,
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() || holds_files(&entry.path())? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_real_dir(path: &Path) -> Result<bool> {
    fs::symlink_metadata(path)
        .map(|metadata| metadata.is_dir())
        .with_context(|| format!("Failed to inspect {}", path.display()))
}

fn run(command: &mut Command) -> Result<Output> {
    let output = command.output().context("Failed to run git")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("Git couldn't check this repository: {}", stderr.trim());
    }
    Ok(output)
}

fn refuse_old_git(code_repo: &Path) -> Result<()> {
    let output = run(checking_git(code_repo).arg("--version"))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let version = text.trim().trim_start_matches("git version ");
    let mut parts = version.split('.').map(str::parse::<u32>);
    let (Some(Ok(major)), Some(Ok(minor))) = (parts.next(), parts.next()) else {
        bail!("Couldn't read the Git version from \"{version}\". Install Git 2.54 or later.");
    };
    if (major, minor) < OLDEST_SAFE_GIT {
        bail!(
            "Git {version} can delete notes when it removes a worktree. Update Git to 2.54 or later."
        );
    }
    Ok(())
}

fn refuse_tracked_thoughts(code_repo: &Path, record: Record) -> Result<()> {
    let prefix = run(checking_git(code_repo).args(["rev-parse", "--show-prefix"]))?;
    if !prefix.stdout.trim_ascii().is_empty() {
        bail!(
            "{} isn't the top folder of its repository. Run this from the top folder.",
            code_repo.display()
        );
    }
    let staged = run(checking_git(code_repo).args(["ls-files", "-z", "--", THOUGHTS_PATHSPEC]))?;
    if !staged.stdout.is_empty() {
        bail!(
            "Git already tracks `thoughts` in this repository, so it could delete your notes. \
             Run `git rm -r --cached thoughts`, which keeps the files."
        );
    }
    refuse_history_with_thoughts(code_repo, record)
}

/// Runs on every sync, so it reads only what is new since the last clean check.
fn refuse_history_with_thoughts(code_repo: &Path, mode: Record) -> Result<()> {
    let git_dir = common_git_dir(code_repo)?;
    let record = git_dir.join("hyprlayer-notes-check");
    // Listed before the check and passed to it, so nothing unread gets recorded as clean.
    let mut tips = lines_of(&run(
        checking_git(code_repo).args(["for-each-ref", "--format=%(objectname)"])
    )?);
    tips.sort();
    tips.dedup();

    let clean = read_clean_tips(&record);
    // A recorded commit may be gone after `git gc`, so a failure falls back to a full check.
    let commits = match commits_with_thoughts(code_repo, &tips, &clean) {
        Err(_) if !clean.is_empty() => commits_with_thoughts(code_repo, &tips, &[])?,
        result => result?,
    };
    if commits.is_empty() {
        // Deepening a shallow clone adds older commits below tips that were already checked.
        if mode == Record::Update && !git_dir.join("shallow").exists() {
            let _ = write_clean_tips(&record, &tips);
        }
        return Ok(());
    }

    let mut contains = checking_git(code_repo);
    contains.args([
        "for-each-ref",
        "--format=%(if)%(symref)%(then)%(else)%(refname:short)%(end)",
    ]);
    for commit in commits.iter().take(25).chain(commits.iter().rev().take(25)) {
        contains.args(["--contains", commit]);
    }
    let mut refs: Vec<_> = lines_of(&run(&mut contains)?)
        .iter()
        .map(|name| format!("`{name}`"))
        .collect();
    if refs.len() > 5 {
        let more = refs.len() - 5;
        refs.truncate(5);
        refs.push(format!("{more} more"));
    }
    if refs.is_empty() {
        refs.push("a commit no branch points to".to_string());
    }
    bail!(
        "Git history here holds `thoughts`: {} (commit {:.10}). Checking that out or merging it \
         in this checkout can overwrite or delete your notes, so don't.",
        refs.join(", "),
        commits[0]
    )
}

fn commits_with_thoughts(
    code_repo: &Path,
    tips: &[String],
    clean: &[String],
) -> Result<Vec<String>> {
    // Over stdin, because thousands of branches overflow a Windows command line.
    let mut input: String = tips.iter().map(|tip| format!("{tip}\n")).collect();
    input.extend(clean.iter().map(|tip| format!("^{tip}\n")));
    input.push_str(&format!("--\n{THOUGHTS_PATHSPEC}\n"));

    let mut child = checking_git(code_repo)
        // Without --full-history Git skips commits whose changes a merge dropped.
        .args(["rev-list", "--all", "--full-history", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to run git")?;
    let sent = child
        .stdin
        .take()
        .map(|mut stdin| stdin.write_all(input.as_bytes()));
    let output = child.wait_with_output().context("Failed to run git")?;
    if !output.status.success() || !matches!(sent, Some(Ok(()))) {
        if is_partial_clone(code_repo) {
            bail!(
                "This is a partial clone without its full history, so Hyprlayer can't tell \
                 whether a branch holds `thoughts`. Use a full clone, or run \
                 `git fetch --refetch --no-filter`."
            );
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "Git couldn't check this repository's history: {}",
            stderr.trim()
        );
    }
    Ok(lines_of(&output))
}

fn is_partial_clone(code_repo: &Path) -> bool {
    checking_git(code_repo)
        .args(["config", "--get-regexp", r"^remote\..*\.promisor$"])
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Empty, meaning check everything, unless every line is a whole object name.
fn read_clean_tips(record: &Path) -> Vec<String> {
    let text = fs::read_to_string(record).unwrap_or_default();
    let tips: Vec<_> = text.lines().map(str::to_string).collect();
    let whole = |tip: &String| {
        matches!(tip.len(), 40 | 64) && tip.bytes().all(|byte| byte.is_ascii_hexdigit())
    };
    if tips.iter().all(whole) {
        tips
    } else {
        Vec::new()
    }
}

fn write_clean_tips(record: &Path, tips: &[String]) -> io::Result<()> {
    let partial = record.with_extension(std::process::id().to_string());
    let text: String = tips.iter().map(|tip| format!("{tip}\n")).collect();
    fs::write(&partial, text)?;
    fs::rename(&partial, record)
}

fn lines_of(output: &Output) -> Vec<String> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// Shared by every worktree of the repository.
fn common_git_dir(code_repo: &Path) -> Result<PathBuf> {
    let output = run(checking_git(code_repo).args([
        "rev-parse",
        "--path-format=absolute",
        "--git-common-dir",
    ]))?;
    let path = String::from_utf8(output.stdout).context("The Git folder isn't UTF-8")?;
    Ok(PathBuf::from(path.trim_end_matches(['\r', '\n'])))
}

fn exclude_from_code_repo(code_repo: &Path) -> Result<()> {
    let info = common_git_dir(code_repo)?.join("info");
    let exclude = info.join("exclude");

    append_exclude_line(&info, &exclude)
        .with_context(|| format!("Couldn't add `{EXCLUDE_LINE}` to {}", exclude.display()))
}

fn has_exclude_line(text: &[u8]) -> bool {
    text.split(|&byte| byte == b'\n')
        .any(|line| line.trim_ascii_end() == EXCLUDE_LINE.as_bytes())
}

fn append_exclude_line(info: &Path, exclude: &Path) -> io::Result<()> {
    fs::create_dir_all(info)?;
    let current = match fs::read(exclude) {
        Ok(current) => current,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error),
    };
    if has_exclude_line(&current) {
        return Ok(());
    }
    let ending = if current.windows(2).any(|pair| pair == b"\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let gap = if current.is_empty() || current.ends_with(b"\n") {
        ""
    } else {
        ending
    };
    // Appended, not rewritten, so a crash can't lose the person's own lines.
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(exclude)?
        .write_all(format!("{gap}{EXCLUDE_LINE}{ending}").as_bytes())
}

fn refuse_reincluded_thoughts(code_repo: &Path) -> Result<()> {
    let check = |flag: &str| {
        checking_git(code_repo)
            .args(["check-ignore", flag, "--no-index", "--", "thoughts/"])
            .output()
            .context("Failed to run git")
    };
    if check("-q")?.status.success() {
        return Ok(());
    }
    let rule = check("-v")?.stdout;
    let rule = String::from_utf8_lossy(&rule);
    let rule = rule.split('\t').next().unwrap_or_default();
    bail!(
        "An ignore rule in this repository brings `thoughts/` back ({rule}), so `git add` would \
         reach your notes. Add `{EXCLUDE_LINE}` as the last line of that file."
    )
}

fn make_guard_repo(thoughts_dir: &Path) -> Result<()> {
    let made = (|| {
        // Checked again at the last moment: `git init` through a link would land in the notes.
        if !is_real_dir(thoughts_dir)? {
            bail!("it is a link");
        }
        run(checking_git(thoughts_dir).args(["init", "--quiet", "--template="]))?;
        let info = thoughts_dir.join(".git").join("info");
        fs::create_dir_all(&info)?;
        fs::write(info.join("exclude"), "*\n")?;
        if guard_state(thoughts_dir)? != Guard::Ready {
            bail!("Git didn't make a usable repository there");
        }
        Ok(())
    })();
    made.with_context(|| {
        format!(
            "Couldn't make the repository that protects {}",
            thoughts_dir.display()
        )
    })
}

/// Git can't stage anything while this exists, so even `git add -f` inside `thoughts/` fails.
fn hold_index_lock(thoughts_dir: &Path) -> Result<()> {
    let lock = thoughts_dir.join(".git").join("index.lock");
    write_new(&lock, LOCK_TEXT).with_context(|| format!("Couldn't write {}", lock.display()))
}

/// Leaves a file that is already there alone.
fn write_new(path: &Path, text: &str) -> io::Result<()> {
    match fs::File::create_new(path) {
        Ok(mut file) => file.write_all(text.as_bytes()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

/// The guard's `*` would hide `searchable/` from ripgrep, which agents search with.
pub fn keep_searchable(thoughts_dir: &Path) {
    let searchable = thoughts_dir.join("searchable");
    if !is_real_dir(&searchable).unwrap_or(false) {
        return;
    }
    let ignore = searchable.join(".ignore");
    let written = write_new(&ignore, SEARCH_IGNORE).and_then(|()| fs::read_to_string(&ignore));
    if !written.is_ok_and(|text| text.trim() == SEARCH_IGNORE.trim()) {
        eprintln!(
            "Left {} as it is. Searches may find no notes until it holds only `!*`.",
            ignore.display()
        );
    }
}
