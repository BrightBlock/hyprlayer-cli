use anyhow::{Context, Result};
use git2::{Repository, Status, StatusOptions};
use std::time::UNIX_EPOCH;

use crate::backends::notes_guard::git;

pub struct GitRepo {
    repo: Repository,
    path: std::path::PathBuf,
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

impl GitRepo {
    pub fn open(path: &std::path::Path) -> Result<Self> {
        let repo = Repository::open(path)
            .with_context(|| format!("Failed to open git repository at {:?}", path))?;
        Ok(Self {
            repo,
            path: path.to_path_buf(),
        })
    }

    pub fn init(path: &std::path::Path) -> Result<Self> {
        let repo = Repository::init(path)
            .with_context(|| format!("Failed to initialize git repository at {:?}", path))?;
        Ok(Self {
            repo,
            path: path.to_path_buf(),
        })
    }

    pub fn is_repo(path: &std::path::Path) -> bool {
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

    pub fn add_all(&self) -> Result<()> {
        let mut index = self.repo.index()?;
        index.add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)?;
        index.write()?;
        Ok(())
    }

    pub fn commit(&self, message: &str) -> Result<()> {
        let tree_id = {
            let mut index = self.repo.index()?;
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
            commit.summary().unwrap_or("(no message)"),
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

    /// Pull with rebase using git command (git2 doesn't support rebase well).
    /// A failed rebase is aborted, so the repository is never left mid-rebase.
    pub fn pull_rebase(&self) -> Result<()> {
        let output = git(&self.path)
            .args(["pull", "--rebase"])
            .output()
            .context("Failed to execute git pull --rebase")?;

        if output.status.success() {
            return Ok(());
        }

        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if self.abort_rebase_in_progress()? {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let conflicts: Vec<&str> = stdout
                .lines()
                .filter(|l| l.starts_with("CONFLICT"))
                .collect();
            anyhow::bail!(
                "git pull --rebase could not apply local commits in {:?}, so the rebase was aborted. Pull and resolve the conflict there, then sync again.\n{}",
                self.path,
                if conflicts.is_empty() {
                    stderr
                } else {
                    conflicts.join("\n")
                }
            );
        }

        anyhow::bail!("git pull --rebase failed: {}", stderr);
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
                String::from_utf8_lossy(&output.stderr).trim()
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
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("git push failed: {}", stderr.trim());
        }

        Ok(())
    }
}
