//! Lowers the risk of Git deleting notes through junctions; see `docs/thoughts-on-windows.md`.
//! Depends on no other module here, so `tests/notes_guard_test.rs` can run it on real repos.

use anyhow::{Context, Result, bail};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const EXCLUDE_LINE: &str = "/thoughts/";
/// Ends every message that offers real symlinks instead of junctions.
pub const TURN_ON_SYMLINKS: &str = "turn on Developer Mode (Settings > System > For developers).\n\
                                    Then run this again:\n    hyprlayer thoughts init";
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
    command.current_dir(without_verbatim_prefix(dir));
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

/// Resolved Windows paths start with `\\?\`, which programs may not accept as a working folder.
fn without_verbatim_prefix(path: &Path) -> PathBuf {
    let plain = path.to_str().and_then(|path| {
        path.strip_prefix(r"\\?\UNC\")
            .map(|share| format!(r"\\{share}"))
            .or_else(|| path.strip_prefix(r"\\?\").map(str::to_string))
    });
    plain.map_or_else(|| path.to_path_buf(), PathBuf::from)
}

/// Never downloads: a partial clone would otherwise fetch its missing history one tree at a time.
fn checking_git(dir: &Path) -> Command {
    let mut command = git(dir);
    command.env("GIT_NO_LAZY_FETCH", "1");
    command
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Junctions {
    /// About to be made, so any doubt refuses them.
    New,
    /// Already there and staying, so they get every guard even where new ones are refused.
    Existing,
}

/// Puts both guards in place, or says why junctions aren't safe in this checkout.
pub fn protect(code_repo: &Path, notes_root: Option<&Path>, junctions: Junctions) -> Result<()> {
    let around = CheckoutsAround::of(code_repo);
    if junctions == Junctions::New {
        return guard_checkout(code_repo, notes_root, || {
            refuse_old_git(code_repo)?;
            around.refuse()
        });
    }
    // Lines first: they only protect, so nothing that stops the guards may stop them.
    let lines = around.exclude_notes();
    let guards = guard_checkout(code_repo, notes_root, || Ok(()));
    let problems: Vec<_> = [guards, lines, around.warn()]
        .into_iter()
        .filter_map(|result| result.err().map(|error| format!("{error:#}")))
        .collect();
    if problems.is_empty() {
        return Ok(());
    }
    bail!(problems.join("\n\n"))
}

fn guard_checkout(
    code_repo: &Path,
    notes_root: Option<&Path>,
    before_writing: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let thoughts_dir = code_repo.join("thoughts");
    if !is_real_dir(&thoughts_dir)? {
        bail!(
            "{} is itself a link, so it can't be protected.\n\n\
             Remove that link, then run:\n    \
             hyprlayer thoughts init",
            thoughts_dir.display()
        );
    }
    let is_notes_repo = notes_root.is_some_and(|root| {
        matches!((fs::canonicalize(root), fs::canonicalize(&thoughts_dir)), (Ok(a), Ok(b)) if a == b)
    });
    let state = guard_state(&thoughts_dir)?;
    if is_notes_repo || state == Guard::SomeoneElses {
        bail!(
            "{} is a Git repository of its own.\n\n\
             Move it elsewhere, then run:\n    \
             hyprlayer thoughts init",
            thoughts_dir.display()
        );
    }
    before_writing()?;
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

/// The checkouts whose Git would reach a linked worktree's notes once the worktree is removed.
#[derive(Default)]
struct CheckoutsAround {
    checkouts: Vec<CheckoutAround>,
    unread: Option<anyhow::Error>,
}

struct CheckoutAround {
    top: PathBuf,
    /// The way from `top` to the worktree.
    inside: PathBuf,
    exclude: PathBuf,
    /// Names these notes in `exclude`.
    line: String,
}

impl CheckoutsAround {
    fn of(code_repo: &Path) -> Self {
        let mut around = Self::default();
        around.unread = around.walk_up(code_repo).err();
        around
    }

    fn walk_up(&mut self, code_repo: &Path) -> Result<()> {
        // An ordinary clone keeps its own `.git`, so Git outside it never reaches in.
        if !is_linked_worktree(code_repo)? {
            return Ok(());
        }
        let worktree = canonical(code_repo)?;
        let mut folder = worktree.parent();
        while let Some(dir) = folder {
            let top = match working_folder_at(dir)? {
                Repository::None => return Ok(()),
                Repository::Bare => None,
                Repository::Checkout(top) => Some(canonical(&top)?),
            };
            // A checkout configured to sit elsewhere, like a bare one, may itself be inside another.
            let Some(top) =
                top.and_then(|top| worktree.ancestors().skip(1).find(|above| *above == top))
            else {
                folder = dir.parent();
                continue;
            };
            let inside = worktree.strip_prefix(top)?;
            let exclude = common_git_dir(top)?.join("info").join("exclude");
            self.checkouts.push(CheckoutAround {
                top: top.to_path_buf(),
                inside: inside.to_path_buf(),
                exclude,
                line: exclude_line_for(inside)?,
            });
            if !is_linked_worktree(top)? {
                return Ok(());
            }
            folder = top.parent();
        }
        Ok(())
    }

    /// Lowers the risk for junctions that are staying; `refuse` still applies to them.
    fn exclude_notes(&self) -> Result<()> {
        let mut result = Ok(());
        for around in &self.checkouts {
            let added = add_exclude_line(&around.exclude, &around.line);
            result = result.and(added);
        }
        result
    }

    fn notes_excluded(&self) -> bool {
        self.checkouts.iter().all(|around| {
            fs::read(&around.exclude).is_ok_and(|text| has_exclude_line(&text, &around.line))
        })
    }

    /// What to say about junctions that are staying; the wording is shared with the desktop app.
    fn warn(&self) -> Result<()> {
        // Without the lines no rule is to blame yet.
        let mut problems = if self.notes_excluded() {
            self.rule_problems()
        } else {
            Vec::new()
        };
        if problems.is_empty() {
            problems.extend(self.enclosed());
        }
        problems.extend(self.unread());
        if problems.is_empty() {
            return Ok(());
        }
        bail!(problems.join("\n\n"))
    }

    fn rule_problems(&self) -> Vec<String> {
        let mut brought_back = Vec::new();
        let mut problems = Vec::new();
        for around in &self.checkouts {
            let top = without_verbatim_prefix(&around.top).display().to_string();
            match around.ignores_notes_once_removed() {
                Ok(true) => {}
                Ok(false) => brought_back.push(top),
                Err(error) => problems.push(format!(
                    "Couldn't check whether Git in {top} ignores this worktree's notes \
                     ({error:#}).\n\
                     Once the worktree is removed, Git there could delete them.\n\n\
                     Put the worktree outside that folder, or {TURN_ON_SYMLINKS}"
                )),
            }
        }
        if !brought_back.is_empty() {
            let rule = format!(
                "An ignore rule in {} brings this worktree's notes back.\n\
                 Once the worktree is removed, Git there can delete them.\n\n\
                 Remove that rule, put the worktree outside \
                 that folder, or {TURN_ON_SYMLINKS}",
                brought_back.join(" and ")
            );
            problems.insert(0, rule);
        }
        problems
    }

    fn refuse(&self) -> Result<()> {
        match self.enclosed().or_else(|| self.unread()) {
            Some(problem) => bail!(problem),
            None => Ok(()),
        }
    }

    /// The wording is shared with the desktop app.
    fn enclosed(&self) -> Option<String> {
        (!self.checkouts.is_empty()).then(|| {
            format!(
                "This worktree is inside another Git checkout.\n\
                 Once it is removed, Git there can delete your notes.\n\n\
                 Put the worktree outside that folder, or {TURN_ON_SYMLINKS}"
            )
        })
    }

    /// The wording is shared with the desktop app.
    fn unread(&self) -> Option<String> {
        self.unread.as_ref().map(|error| {
            format!(
                "Couldn't tell whether this worktree is inside another Git checkout, where Git \
                 could delete your notes ({error:#}).\n\n\
                 Fix that, or {TURN_ON_SYMLINKS}"
            )
        })
    }
}

impl CheckoutAround {
    /// Asked in an empty copy, because the worktree's own `.gitignore` counts only until removal.
    fn ignores_notes_once_removed(&self) -> Result<bool> {
        let git_dir = path_from(run(checking_git(&self.top).args([
            "rev-parse",
            "--path-format=absolute",
            "--git-dir",
        ]))?)?;
        let copy = tempfile::tempdir().context("Couldn't make a temporary folder")?;
        let (mut from, mut to) = (self.top.clone(), copy.path().to_path_buf());
        for part in self.inside.components() {
            copy_ignore_rules(&from, &to)?;
            from.push(part);
            to.push(part);
            fs::create_dir(&to)?;
        }
        fs::create_dir(to.join("thoughts"))?;

        // The folder settles it: Git never looks for files to add inside an ignored one.
        let output = checking_git(copy.path())
            .arg("--git-dir")
            .arg(git_dir)
            .args(["--work-tree=.", "check-ignore", "-q", "--no-index", "--"])
            // `./`, because Git reads a leading `:` as pathspec magic.
            .arg(Path::new(".").join(&self.inside).join("thoughts"))
            .output()
            .context("Failed to run git")?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => bail!("{}", String::from_utf8_lossy(&output.stderr).trim()),
        }
    }
}

fn copy_ignore_rules(from: &Path, to: &Path) -> Result<()> {
    let rules = from.join(".gitignore");
    let copied = match fs::symlink_metadata(&rules) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        // Git doesn't follow a linked `.gitignore` either.
        Ok(metadata) if !metadata.is_file() => return Ok(()),
        Err(error) => Err(error),
        Ok(_) => fs::read(&rules).and_then(|text| fs::write(to.join(".gitignore"), text)),
    };
    copied.with_context(|| format!("Couldn't read {}", rules.display()))
}

enum Repository {
    None,
    Bare,
    Checkout(PathBuf),
}

fn working_folder_at(dir: &Path) -> Result<Repository> {
    let rev_parse = |question: &str| {
        checking_git(dir)
            // English, so "no repository" can be told from a repository Git won't read.
            .env("LC_ALL", "C")
            .env("GIT_DISCOVERY_ACROSS_FILESYSTEM", "1")
            .env_remove("GIT_CEILING_DIRECTORIES")
            // Only reads, so a setting against running Git in bare repositories needn't stop it.
            .args(["-c", "safe.bareRepository=all", "rev-parse", question])
            .output()
            .context("Failed to run git")
    };
    let inside = rev_parse("--is-inside-work-tree")?;
    if !inside.status.success() {
        let stderr = String::from_utf8_lossy(&inside.stderr);
        if stderr.contains("not a git repository (or any") {
            return Ok(Repository::None);
        }
        bail!("Git in {} says: {}", dir.display(), stderr.trim());
    }
    if inside.stdout.trim_ascii() != b"true" {
        return Ok(Repository::Bare);
    }
    let top = rev_parse("--show-toplevel")?;
    if !top.status.success() {
        let stderr = String::from_utf8_lossy(&top.stderr);
        bail!("Git in {} says: {}", dir.display(), stderr.trim());
    }
    Ok(Repository::Checkout(path_from(top)?))
}

/// Resolves links and case, so one spelling of a folder can be found inside another.
fn canonical(path: &Path) -> Result<PathBuf> {
    fs::canonicalize(path).with_context(|| format!("Couldn't resolve {}", path.display()))
}

fn is_linked_worktree(checkout: &Path) -> Result<bool> {
    let output =
        run(checking_git(checkout).args(["rev-parse", "--path-format=absolute", "--git-dir"]))?;
    Ok(canonical(&path_from(output)?)? != canonical(&common_git_dir(checkout)?)?)
}

/// `inside` is the way from a checkout's top folder to the worktree.
fn exclude_line_for(inside: &Path) -> Result<String> {
    let mut line = String::new();
    for part in inside.components() {
        let name = part
            .as_os_str()
            .to_str()
            .filter(|name| !name.contains(['\n', '\r']))
            .with_context(|| format!("{} can't be named in an ignore file", inside.display()))?;
        line.push('/');
        for character in name.chars() {
            if matches!(character, '[' | '*' | '?' | '\\') {
                line.push('\\');
            }
            line.push(character);
        }
    }
    line.push_str("/thoughts/");
    Ok(line)
}

/// What is wrong with a checkout that has junctions, found without writing anything.
pub fn problems(code_repo: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let around = CheckoutsAround::of(code_repo);
    if !guards_in_place(code_repo).unwrap_or(false) || !around.notes_excluded() {
        found.push(
            "The files that keep Git away from your notes are missing or incomplete.\n\n\
             To put them back, run:\n    \
             hyprlayer thoughts sync"
                .to_string(),
        );
    }
    let risks = refuse_old_git(code_repo)
        .and_then(|()| refuse_tracked_thoughts(code_repo, Record::ReadOnly))
        .and_then(|()| refuse_reincluded_unless_unguarded(code_repo));
    if let Err(error) = risks {
        found.push(format!("{error:#}"));
    }
    if let Err(error) = around.warn() {
        found.push(format!("{error:#}"));
    }
    found
}

fn guards_in_place(code_repo: &Path) -> Result<bool> {
    let thoughts_dir = code_repo.join("thoughts");
    Ok(is_real_dir(&thoughts_dir)?
        && guard_state(&thoughts_dir)? == Guard::Ready
        && fs::symlink_metadata(thoughts_dir.join(".git").join("index.lock")).is_ok()
        && has_exclude_line(
            &fs::read(common_git_dir(code_repo)?.join("info").join("exclude"))?,
            EXCLUDE_LINE,
        ))
}

/// Without our exclude line this would only repeat that the guards are missing.
fn refuse_reincluded_unless_unguarded(code_repo: &Path) -> Result<()> {
    let exclude = common_git_dir(code_repo)?.join("info").join("exclude");
    if fs::read(exclude).is_ok_and(|text| has_exclude_line(&text, EXCLUDE_LINE)) {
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

/// Only a finished guard is surely Hyprlayer's; an unused repo may be one a person just made.
pub fn is_finished_guard(thoughts_dir: &Path) -> bool {
    matches!(guard_state(thoughts_dir), Ok(Guard::Ready))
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
            "Git already tracks `thoughts` in this repository, so it could delete your notes.\n\n\
             To stop that and keep the files, run:\n    \
             git rm -r --cached thoughts"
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
        "Git history here holds `thoughts`: {} (commit {:.10}).\n\
         Checking that out or merging it in this checkout can overwrite or delete your notes, so \
         don't.",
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
                 whether a branch holds `thoughts`.\n\n\
                 Use a full clone, or run:\n    \
                 git fetch --refetch --no-filter"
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
    path_from(run(checking_git(code_repo).args([
        "rev-parse",
        "--path-format=absolute",
        "--git-common-dir",
    ]))?)
}

fn path_from(output: Output) -> Result<PathBuf> {
    let path = String::from_utf8(output.stdout).context("A folder's name isn't UTF-8")?;
    Ok(PathBuf::from(path.trim_end_matches(['\r', '\n'])))
}

fn exclude_from_code_repo(code_repo: &Path) -> Result<()> {
    let exclude = common_git_dir(code_repo)?.join("info").join("exclude");
    add_exclude_line(&exclude, EXCLUDE_LINE)
}

/// Adds `line` to an ignore file unless it is there, and keeps everything else in the file.
pub fn add_exclude_line(exclude: &Path, line: &str) -> Result<()> {
    append_exclude_line(exclude, line)
        .with_context(|| format!("Couldn't add `{line}` to {}", exclude.display()))
}

fn has_exclude_line(text: &[u8], line: &str) -> bool {
    text.split(|&byte| byte == b'\n')
        .any(|found| found.trim_ascii_end() == line.as_bytes())
}

fn append_exclude_line(exclude: &Path, line: &str) -> io::Result<()> {
    if let Some(info) = exclude.parent() {
        fs::create_dir_all(info)?;
    }
    let current = match fs::read(exclude) {
        Ok(current) => current,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error),
    };
    if has_exclude_line(&current, line) {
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
        .write_all(format!("{gap}{line}{ending}").as_bytes())
}

fn refuse_reincluded_thoughts(code_repo: &Path) -> Result<()> {
    let check = |flag: &str| {
        // No slash at the end: that would ask about something inside the folder instead.
        checking_git(code_repo)
            .args(["check-ignore", flag, "--no-index", "--", "thoughts"])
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
         reach your notes.\n\n\
         Add this as the last line of that file:\n    \
         {EXCLUDE_LINE}"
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

/// Takes back what `keep_searchable` wrote, unless a person changed it.
pub fn forget_searchable(thoughts_dir: &Path) {
    let ignore = thoughts_dir.join("searchable").join(".ignore");
    if fs::read_to_string(&ignore).is_ok_and(|text| text == SEARCH_IGNORE) {
        let _ = fs::remove_file(&ignore);
    }
}
