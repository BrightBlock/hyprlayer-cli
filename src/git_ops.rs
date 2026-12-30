use anyhow::{Context, Result};
use git2::{Repository, Status, StatusOptions};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::UNIX_EPOCH;

use crate::backends::notes_guard::git;
use crate::deletions::{self, Change, Tracked};
use crate::redact::{redact, redact_remote};

const SKIP_WORKTREE: u16 = git2::IndexEntryExtendedFlag::SKIP_WORKTREE.bits();

pub struct GitRepo {
    repo: Repository,
    path: PathBuf,
}

/// What Git calls `text` as it is, and with the line endings it stores on Windows.
pub fn blob_ids(text: &[u8]) -> Vec<String> {
    let mut stored = text.to_vec();
    let mut next = text.iter().skip(1);
    stored.retain(|&byte| !(next.next() == Some(&b'\n') && byte == b'\r'));
    [text, &stored]
        .into_iter()
        .filter_map(|text| git2::Oid::hash_object(git2::ObjectType::Blob, text).ok())
        .map(|id| id.to_string())
        .collect()
}

const AFTER_PULL_FAILED: &str = "Your notes are committed on this computer, but not pushed.\n\
                                 Fix the problem above, then sync again.";

fn pull_failed(reason: &str) -> String {
    format!("Couldn't pull the notes: {reason}\n\n{AFTER_PULL_FAILED}")
}

/// Drops lines from the middle of long output, or the desktop app would cut the message's start.
fn shortened(text: &str) -> String {
    const HALF: usize = 400;
    let mut before = 0;
    let mut lines = Vec::new();
    for line in text.split('\n') {
        let after = before + line.len();
        // Progress such as `Rebasing (1/1)` ends in a bare `\r`.
        let last = line.trim_end().rsplit('\r').next().unwrap_or_default();
        let is_reason = last.starts_with("error:") || last.starts_with("fatal:");
        if before < HALF || after + HALF >= text.len() || is_reason {
            lines.push(line);
        } else if lines.last() != Some(&"…") {
            lines.push("…");
        }
        before = after + 1;
    }
    lines.join("\n")
}

impl GitRepo {
    pub fn open(path: &Path) -> Result<Self> {
        let repo = Repository::open(path)
            .with_context(|| format!("Failed to open git repository at {:?}", path))?;
        Ok(Self {
            repo,
            path: path.to_path_buf(),
        })
    }

    pub fn init(path: &Path) -> Result<Self> {
        let repo = Repository::init(path)
            .with_context(|| format!("Failed to initialize git repository at {:?}", path))?;
        Ok(Self {
            repo,
            path: path.to_path_buf(),
        })
    }

    pub fn is_repo(path: &Path) -> bool {
        Repository::open(path).is_ok()
    }

    fn statuses(&self) -> Result<git2::Statuses<'_>> {
        let mut opts = StatusOptions::new();
        opts.include_untracked(true);
        Ok(self.repo.statuses(Some(&mut opts))?)
    }

    pub fn status(&self) -> Result<String> {
        let statuses = self.statuses()?;

        if statuses.is_empty() {
            return Ok("No changes to commit".to_string());
        }

        let result: String = statuses
            .iter()
            .filter_map(|entry| {
                let path = entry.path()?;
                let s = entry.status();
                let label = match s {
                    _ if s.contains(Status::WT_NEW) => "untracked",
                    _ if s.contains(Status::WT_MODIFIED) => "modified",
                    _ if s.contains(Status::INDEX_NEW) => "added",
                    _ if s.contains(Status::INDEX_DELETED) || s.contains(Status::WT_DELETED) => {
                        "deleted"
                    }
                    _ => "unknown",
                };
                Some(format!("  {:<10} {}\n", label, path))
            })
            .collect();

        Ok(result)
    }

    pub fn has_changes(&self) -> Result<bool> {
        Ok(!self.statuses()?.is_empty())
    }

    /// Microsoft's Git makes sparse indexes by default, and libgit2 can't open them.
    fn index(&self) -> Result<git2::Index> {
        self.repo.index().map_err(|error| {
            if !error.message().contains("'sdir'") {
                return error.into();
            }
            // Not `sparse-checkout reapply`: it deletes ignored files outside the checkout.
            anyhow::anyhow!(
                "The notes repository in {} uses a sparse index, which Hyprlayer can't read, so \
                 nothing was committed.\n\n\
                 To fix it, run these two commands in that folder:\n    \
                 git config --worktree index.sparse false\n    \
                 git update-index --force-write-index\n\
                 Then try again.",
                self.path.display()
            )
        })
    }

    /// Unlike `has_changes`, skips what a commit wouldn't hold, such as notes a sparse checkout omits.
    pub fn has_staged_changes(&self) -> Result<bool> {
        let index = self.index()?;
        let head = self.repo.head().ok().map(|head| head.peel_to_tree());
        let diff = self
            .repo
            .diff_tree_to_index(head.transpose()?.as_ref(), Some(&index), None)?;
        Ok(diff.deltas().len() > 0)
    }

    /// Whether a commit has the message `thoughts sync`, its hook or `init` writes.
    pub fn has_sync_commit(&self) -> bool {
        let Ok(mut commits) = self.repo.revwalk() else {
            return false;
        };
        commits.push_head().is_ok()
            && commits.map_while(Result::ok).any(|id| {
                self.repo.find_commit(id).is_ok_and(|commit| {
                    [
                        "Sync thoughts - ",
                        "Auto-sync with commit: ",
                        "Initial thoughts repository setup",
                    ]
                    .iter()
                    .any(|start| commit.message_bytes().starts_with(start.as_bytes()))
                })
            })
    }

    pub fn tracks_notes_in(&self, folder: &Path) -> Result<bool> {
        let index = self.index()?;
        Ok(index.iter().any(|entry| {
            deletions::is_under(Path::new(&*String::from_utf8_lossy(&entry.path)), folder)
        }))
    }

    /// Stops if any of `folders` is gone together with the notes tracked in it.
    pub fn refuse_missing_folders(&self, folders: &[PathBuf]) -> Result<()> {
        let index = self.index()?;
        let tracked: Vec<_> = index
            .iter()
            .filter(|entry| entry.flags_extended & SKIP_WORKTREE == 0)
            .map(|entry| PathBuf::from(String::from_utf8_lossy(&entry.path).into_owned()))
            .collect();
        deletions::refuse_missing_folders(&self.path, folders, &tracked)
    }

    /// Leaves the index on disk alone if a note that may still exist would be dropped.
    pub fn add_all(&self, linked: &[PathBuf]) -> Result<()> {
        let mut index = self.index()?;
        let left_out: Vec<_> = index
            .iter()
            .filter(|entry| entry.flags_extended & SKIP_WORKTREE != 0)
            .collect();
        let added = index.add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None);
        if let Err(error) = added {
            // Without Developer Mode, libgit2 fails on a tracked link that is now a junction.
            let before = git2::Index::open(index.path().unwrap_or(Path::new("")))?;
            deletions::refuse_junctions(&self.repo, &before, Tracked::Everything)?;
            return Err(error).with_context(|| {
                format!(
                    "Git couldn't read everything in {}, so nothing was committed.",
                    self.path.display()
                )
            });
        }
        // `add_all` takes notes a sparse checkout leaves off the disk for deleted ones.
        for entry in left_out {
            let path = String::from_utf8_lossy(&entry.path).into_owned();
            if index.get_path(Path::new(&path), 0).is_none() {
                index.add(&entry)?;
            }
        }
        deletions::refuse_junctions(&self.repo, &index, Tracked::Links)?;
        deletions::refuse_unproven(&self.repo, &index, linked)?;
        index.write()?;
        Ok(())
    }

    pub fn commit(&self, message: &str) -> Result<()> {
        let tree_id = {
            let mut index = self.index()?;
            index.write()?;
            index.write_tree()?
        };

        let tree = self.repo.find_tree(tree_id)?;

        let sig = self.repo.signature()?;

        let head_commit = self
            .repo
            .head()
            .ok()
            .and_then(|head| head.target())
            .and_then(|oid| self.repo.find_commit(oid).ok());

        let parents: Vec<_> = head_commit.iter().collect();

        let _commit_id =
            self.repo
                .commit(Some("HEAD"), &sig, &sig, message, &tree, parents.as_slice())?;

        Ok(())
    }

    pub fn get_last_commit(&self) -> Result<String> {
        let head = self.repo.head().context("Repository has no HEAD commit")?;

        let commit = self
            .repo
            .find_commit(head.target().context("HEAD has no target")?)
            .context("Could not find HEAD commit")?;

        let time = commit.time();
        let seconds = time.seconds().unsigned_abs();
        let datetime = UNIX_EPOCH + std::time::Duration::from_secs(seconds);
        let timestamp = chrono_humanize::HumanTime::from(datetime);

        Ok(format!(
            "{} {} ({})",
            commit.id(),
            // Git puts the remote's address in the message of a merge.
            redact(commit.summary().unwrap_or("(no message)")),
            timestamp.to_text_en(
                chrono_humanize::Accuracy::Rough,
                chrono_humanize::Tense::Present
            )
        ))
    }

    pub fn remote_url(&self) -> Option<String> {
        let remote = self.repo.find_remote("origin").ok()?;
        remote.url().map(String::from)
    }

    /// Git's stderr without the passwords and tokens in this repository's remote addresses.
    fn said(&self, output: &Output) -> String {
        let said = redact(&String::from_utf8_lossy(&output.stderr));
        // Names every address, also of a remote with several.
        let Ok(remotes) = self.git_output(&["remote", "-v"]) else {
            return said;
        };
        // Each line is `<name>\t<address> (push)`.
        String::from_utf8_lossy(&remotes.stdout)
            .lines()
            .filter_map(|line| Some(line.split_once('\t')?.1.rsplit_once(" (")?.0))
            .fold(said, |said, address| redact_remote(&said, address))
    }

    /// Pull with rebase using git command (git2 doesn't support rebase well).
    /// A failed rebase is aborted, so the repository is never left mid-rebase.
    pub fn pull_rebase(&self) -> Result<()> {
        let output = if cfg!(windows) {
            self.pull_around_junctions()?
        } else {
            self.git_output(&["pull", "--rebase"])?
        };
        if output.status.success() {
            return Ok(());
        }

        let stderr = shortened(self.said(&output).trim());
        // Asked before the abort, because Git translates its CONFLICT lines.
        let conflicted = self
            .git_output(&["ls-files", "--unmerged"])
            .is_ok_and(|unmerged| !unmerged.stdout.is_empty());
        let path = self.path.display();
        if !self.abort_rebase_in_progress()? {
            anyhow::bail!(pull_failed(&stderr));
        }
        // The desktop app takes `git pull --rebase` in an error for a conflict.
        if !conflicted {
            anyhow::bail!(
                "Git could not apply local commits in {path}, so the rebase was aborted.\n\
                 {stderr}\n\n{AFTER_PULL_FAILED}"
            );
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut conflicts: Vec<_> = stdout
            .lines()
            .filter(|line| line.starts_with("CONFLICT"))
            // They can quote a commit's subject.
            .map(redact)
            .collect();
        if conflicts.is_empty() {
            conflicts.push(stderr);
        }
        anyhow::bail!(
            "git pull --rebase could not apply local commits in {path}, so the rebase was aborted.\n\
             {}\n\
             Your notes are committed on this computer, but not pushed.\n\n\
             To resolve the conflict, run this in that folder and follow what Git says:\n    \
             git pull --rebase\n\
             Then sync again.",
            deletions::list_some(&conflicts)
        );
    }

    /// `git pull --rebase` in steps, to stop before Git writes over or through a junction.
    fn pull_around_junctions(&self) -> Result<Output> {
        // Where this branch left a remote that was rewritten; only the reflog before the fetch knows.
        let fork = self.git_output(&["merge-base", "--fork-point", "@{upstream}", "HEAD"])?;
        let fork = String::from_utf8_lossy(&fork.stdout).trim().to_string();
        let fetch = self.git_output(&["fetch"])?;
        if !fetch.status.success() {
            return Ok(fetch);
        }
        let theirs = self.fetched_commit()?;
        let rewritten = !fork.is_empty() && !self.is_ancestor(&fork, &theirs)?;
        let base = if rewritten { &fork } else { &theirs };
        let top = self.repo.workdir().unwrap_or(&self.path);
        let changes = self.changes_of_pull(base, &theirs)?;
        deletions::refuse_pull_over_junctions(top, &changes)?;

        // What `git pull --rebase` runs, on the commit just checked rather than a newer one.
        let mut args = if self.is_ancestor("HEAD", &theirs)? {
            vec!["merge", "--ff-only", &theirs]
        } else {
            vec!["rebase", "--onto", &theirs, base]
        };
        if self.pull_autostashes() {
            args.insert(1, "--autostash");
        }
        self.git_output(&args)
    }

    fn git_output(&self, args: &[&str]) -> Result<Output> {
        git(&self.path)
            .args(args)
            .output()
            .context("Failed to run git")
    }

    fn is_ancestor(&self, old: &str, new: &str) -> Result<bool> {
        let output = self.git_output(&["merge-base", "--is-ancestor", old, new])?;
        Ok(output.status.success())
    }

    /// `git merge` doesn't read the settings `git pull --rebase` does.
    fn pull_autostashes(&self) -> bool {
        let config = self.repo.config();
        config.is_ok_and(|config| {
            ["pull.autostash", "rebase.autostash"]
                .iter()
                .find_map(|name| config.get_bool(name).ok())
                .unwrap_or(false)
        })
    }

    /// The commit `git pull` would take from the last fetch.
    fn fetched_commit(&self) -> Result<String> {
        let fetched = std::fs::read(self.repo.path().join("FETCH_HEAD")).map_err(|error| {
            anyhow::anyhow!(pull_failed(&format!("FETCH_HEAD can't be read: {error}")))
        })?;
        let fetched = String::from_utf8_lossy(&fetched);
        let mut commits = fetched
            .lines()
            .filter_map(|line| line.split_once("\t\t").map(|(commit, _)| commit));
        match (commits.next(), commits.next()) {
            (Some(commit), None) => Ok(commit.to_string()),
            (None, _) => anyhow::bail!(pull_failed(
                "Your configuration specifies to merge with a branch from the remote, but no such \
                 ref was fetched."
            )),
            _ => anyhow::bail!(pull_failed("Cannot rebase onto multiple branches.")),
        }
    }

    /// Replaying a local commit writes its paths too, even those a later one removes.
    fn changes_of_pull(&self, base: &str, theirs: &str) -> Result<Vec<Change>> {
        let raw = ["--raw", "-z", "--no-renames"];
        let incoming = [&["diff-tree", "-r"], &raw[..], &["HEAD", theirs]].concat();
        let replayed = format!("{base}..HEAD");
        let log = ["-c", "log.showRoot=true", "log", "--format="];
        let options = ["--no-merges", "--no-show-signature", &replayed];
        let replayed = [&log[..], &raw, &options].concat();

        let mut changes = Vec::new();
        for args in [incoming, replayed] {
            let output = self.git_output(&args)?;
            if !output.status.success() {
                anyhow::bail!(
                    "Couldn't tell what the pull would change, so nothing was pulled. Git says: {}\n\n\
                     {AFTER_PULL_FAILED}",
                    shortened(self.said(&output).trim())
                );
            }
            // Each path follows a field like `:100644 120000 <old> <new> T`.
            let mut fields = output.stdout.split(|&byte| byte == 0);
            while let (Some(modes), Some(path)) = (fields.next(), fields.next()) {
                let mode = String::from_utf8_lossy(modes);
                let mode = mode.split(' ').nth(1).unwrap_or_default();
                changes.push(Change {
                    path: PathBuf::from(String::from_utf8_lossy(path).into_owned()),
                    writes_file: mode != "000000" && mode != "160000",
                });
            }
        }
        Ok(changes)
    }

    fn abort_rebase_in_progress(&self) -> Result<bool> {
        let git_dir = self.repo.path();
        let in_progress = ["rebase-merge", "rebase-apply"]
            .iter()
            .any(|d| git_dir.join(d).exists());
        if !in_progress {
            return Ok(false);
        }
        let output = git(&self.path)
            .args(["rebase", "--abort"])
            .output()
            .context("Failed to execute git rebase --abort")?;
        if !output.status.success() {
            anyhow::bail!(
                "git rebase --abort failed in {:?}: {}",
                self.path,
                self.said(&output).trim()
            );
        }
        Ok(true)
    }

    /// Whether HEAD has commits its upstream lacks; `None` without an upstream.
    pub fn ahead_of_upstream(&self) -> Option<bool> {
        let head = self.repo.head().ok()?;
        let local = head.target()?;
        let upstream = git2::Branch::wrap(head).upstream().ok()?.get().target()?;
        let (ahead, _) = self.repo.graph_ahead_behind(local, upstream).ok()?;
        Some(ahead > 0)
    }

    pub fn has_commits(&self) -> bool {
        self.repo.head().is_ok_and(|head| head.target().is_some())
    }

    pub fn push(&self) -> Result<()> {
        self.run_push(&["push"])
    }

    /// Pushes a branch with no upstream yet to `origin`, the remote `remote_url` reads.
    pub fn push_set_upstream(&self) -> Result<()> {
        self.run_push(&["push", "--set-upstream", "origin", "HEAD"])
    }

    fn run_push(&self, args: &[&str]) -> Result<()> {
        let output = git(&self.path)
            .args(args)
            .output()
            .context("Failed to execute git push")?;

        if !output.status.success() {
            anyhow::bail!("git push failed: {}", self.said(&output).trim());
        }

        Ok(())
    }
}
