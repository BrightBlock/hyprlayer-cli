use anyhow::Result;
use colored::Colorize;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::common::{FilesystemDirs, NotesRoot};
use super::{BackendContext, StatusReport, ThoughtsBackend, common, notes_guard, search_copies};
use crate::config::expand_path;
use crate::deletions::list_some;
use crate::git_ops::GitRepo;
use crate::hooks;

pub struct GitBackend;

impl ThoughtsBackend for GitBackend {
    fn init(&self, ctx: &BackendContext) -> Result<()> {
        let git = ctx.effective.backend.require_git()?;
        let mapped =
            ctx.effective.mapped_name.as_deref().ok_or_else(|| {
                anyhow::anyhow!("Cannot create thoughts tree: repo is not mapped")
            })?;
        let dirs = FilesystemDirs {
            repos_dir: &git.repos_dir,
            global_dir: &git.global_dir,
            user: &ctx.effective.user,
            mapped_name: mapped,
        };

        let root = expand_path(&git.thoughts_repo);
        fs::create_dir_all(&root)?;

        common::setup_directory_structure_at(&root, &dirs)?;
        initialize_git_if_needed(&root)?;
        common::setup_symlinks_into(&root, ctx.code_repo, &dirs)?;

        hooks::setup_git_hooks(ctx.code_repo, true)?;
        Ok(())
    }

    fn sync(&self, ctx: &BackendContext, message: Option<&str>) -> Result<()> {
        let git = ctx.effective.backend.require_git()?;

        let thoughts_dir = ctx.code_repo.join("thoughts");
        if !thoughts_dir.exists() {
            return Err(anyhow::anyhow!(
                "Thoughts not initialized for this repository. Run 'hyprlayer thoughts init' first."
            ));
        }

        let expanded_repo = expand_path(&git.thoughts_repo);
        if !expanded_repo.exists() {
            return Err(anyhow::anyhow!(
                "Thoughts repository not found at {}",
                git.thoughts_repo
            ));
        }

        let git_repo = GitRepo::open(&expanded_repo)?;
        git_repo.add_all(&linked_folders(ctx, &thoughts_dir, &expanded_repo))?;

        let had_changes = git_repo.has_staged_changes()?;
        if had_changes {
            let commit_message = message.map(|s| s.to_string()).unwrap_or_else(|| {
                format!(
                    "Sync thoughts - {}",
                    chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
                )
            });
            git_repo.commit(&commit_message)?;
        }

        // After the commit, so an error that stops it is the first thing shown.
        let refreshed = refresh_search_copies(ctx, &git_repo, &expanded_repo)
            .unwrap_or_else(|e| Some(format!("{e:#}")));
        if let Some(problem) = refreshed {
            eprintln!(
                "{}",
                format!("Warning: `thoughts/searchable/` is out of date.\n{problem}").yellow()
            );
        }

        if git_repo.remote_url().is_none() {
            return Ok(());
        }

        if git_repo.ahead_of_upstream().is_none() {
            if git_repo.has_commits() {
                git_repo.push_set_upstream()?;
            }
            return Ok(());
        }

        git_repo.pull_rebase()?;

        if had_changes || git_repo.ahead_of_upstream().unwrap_or(false) {
            git_repo.push()?;
        }

        Ok(())
    }

    fn status(&self, ctx: &BackendContext) -> Result<StatusReport> {
        use std::path::MAIN_SEPARATOR_STR as SEP;
        let mut lines = Vec::new();
        let git = ctx.effective.backend.require_git()?;
        let expanded_repo = expand_path(&git.thoughts_repo);

        lines.push(format!("  Repository: {}", git.thoughts_repo.cyan()));
        if let Some(name) = &ctx.effective.mapped_name {
            lines.push(format!(
                "  Full path: {}{SEP}{}{SEP}{}",
                git.thoughts_repo.cyan(),
                git.repos_dir.cyan(),
                name.cyan()
            ));
        }
        lines.push(String::new());

        if !expanded_repo.exists() {
            lines.push(
                format!("Thoughts repository not found at {}", git.thoughts_repo)
                    .red()
                    .to_string(),
            );
            return Ok(StatusReport { lines });
        }

        lines.push(format!("{}", "Thoughts Repository Git Status:".yellow()));

        let git_repo = match GitRepo::open(&expanded_repo) {
            Ok(repo) => repo,
            Err(e) => {
                lines.push(format!("  Error: {}", e.to_string().red()));
                return Ok(StatusReport { lines });
            }
        };

        let last_commit = git_repo
            .get_last_commit()
            .unwrap_or_else(|_| "No commits yet".bright_black().to_string());
        lines.push(format!("  Last commit: {}", last_commit));

        let remote_status = git_repo
            .remote_url()
            .map(|_| "origin configured".green().to_string())
            .unwrap_or_else(|| "No remote configured".bright_black().to_string());
        lines.push(format!("  Remote: {}", remote_status));

        match git_repo.has_changes() {
            Ok(true) => {
                lines.push(String::new());
                lines.push(format!("{}", "Uncommitted changes:".yellow()));
                let status_output = git_repo.status()?;
                for line in status_output.lines() {
                    lines.push(line.to_string());
                }
                lines.push(String::new());
                lines.push(
                    "Run 'hyprlayer thoughts sync' to commit these changes"
                        .bright_black()
                        .to_string(),
                );
            }
            Ok(false) => {
                lines.push(String::new());
                lines.push(format!("{}", "No uncommitted changes".green()));
            }
            Err(e) => lines.push(format!("  Error checking status: {}", e)),
        }

        Ok(StatusReport { lines })
    }
}

fn initialize_git_if_needed(thoughts_repo_root: &Path) -> Result<()> {
    if GitRepo::is_repo(thoughts_repo_root) {
        return Ok(());
    }

    GitRepo::init(thoughts_repo_root)?;

    let gitignore = "# OS files\n.DS_Store\nThumbs.db\n\n# Editor files\n.vscode/\n.idea/\n*.swp\n*.swo\n*~\n\n# Temporary files\n*.tmp\n*.bak\n";
    let ignore_file = thoughts_repo_root.join(".gitignore");
    if fs::symlink_metadata(&ignore_file).is_err() {
        fs::write(&ignore_file, gitignore)?;
    } else {
        let patterns = gitignore
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with('#'));
        for pattern in patterns {
            notes_guard::add_exclude_line(&ignore_file, pattern)?;
        }
    }

    let git_repo = GitRepo::open(thoughts_repo_root)?;
    git_repo.add_all(&[])?;
    git_repo.commit("Initial thoughts repository setup")?;

    Ok(())
}

/// Where Hyprlayer's own links in `thoughts/` lead inside the notes repository.
fn linked_folders(ctx: &BackendContext, thoughts_dir: &Path, root: &Path) -> Vec<PathBuf> {
    [ctx.effective.user.as_str(), "shared", "global"]
        .iter()
        .filter_map(|name| common::stored_target(&thoughts_dir.join(name)))
        .filter_map(|target| search_copies::path_inside(&target, root))
        .collect()
}

/// Says why, if the copies had to stay; the notes themselves can still be synced then.
fn refresh_search_copies(
    ctx: &BackendContext,
    git_repo: &GitRepo,
    root: &Path,
) -> Result<Option<String>> {
    let thoughts_dir = ctx.code_repo.join("thoughts");
    if !fs::symlink_metadata(&thoughts_dir)?.is_dir() {
        return Ok(Some("`thoughts/` itself is a link or a file.".to_string()));
    }
    let search_dir = thoughts_dir.join("searchable");
    if fs::symlink_metadata(&search_dir).is_ok_and(|metadata| metadata.is_file()) {
        return Ok(Some("It is a file, not a folder.".to_string()));
    }
    let roots: Vec<_> = NotesRoot::of(&ctx.effective.backend).into_iter().collect();
    let area = search_copies::NotesArea::of(&thoughts_dir, &roots);
    for name in [ctx.effective.user.as_str(), "shared", "global"] {
        let link = thoughts_dir.join(name);
        if !fs::symlink_metadata(&link).is_ok_and(|metadata| metadata.is_symlink()) {
            continue;
        }
        match fs::canonicalize(&link) {
            Err(error) => {
                // Git drops a folder with its last note, for example when a pull deletes it.
                let emptied = error.kind() == io::ErrorKind::NotFound
                    && common::stored_target(&link)
                        .and_then(|target| search_copies::path_inside(&target, root))
                        .is_some_and(|folder| {
                            git_repo
                                .tracks_notes_in(&folder)
                                .is_ok_and(|tracks| !tracks)
                        });
                return Ok(Some(if emptied {
                    format!(
                        "The folder {} leads to is gone, and Git tracks no notes in it.\n\n\
                         To fix it, run this in this repository:\n    \
                         hyprlayer thoughts init",
                        link.display()
                    )
                } else {
                    format!("Couldn't read {}: {error}", link.display())
                }));
            }
            Ok(real) if !area.contains(&real) => {
                return Ok(Some(format!(
                    "{} leads outside your notes folder.\n\n\
                     To fix it, run this in this repository:\n    \
                     hyprlayer thoughts init",
                    link.display()
                )));
            }
            Ok(_) => {}
        }
    }
    let notes = search_copies::list_notes(&thoughts_dir, &roots)?;

    // Never opened when it's a link: clearing would reach the folder behind it.
    if fs::symlink_metadata(&search_dir).is_ok_and(|metadata| metadata.is_symlink()) {
        common::remove_link_if_present(&search_dir)?;
    }
    let sources = search_copies::Sources::of(&thoughts_dir, &notes);
    let kept = search_copies::clear(&search_dir, &sources, &roots);

    fs::create_dir_all(&search_dir)?;
    if notes_guard::is_guard(&thoughts_dir) {
        notes_guard::keep_searchable(&thoughts_dir);
    }

    let mut blocked = Vec::new();
    for note in notes {
        let copy = search_dir.join(&note.shown);
        // Checked above the copy too, so nothing is written through a person's link.
        if copy
            .ancestors()
            .any(|path| kept.iter().any(|kept| kept == path))
        {
            blocked.push(copy);
            continue;
        }
        if let Some(parent) = copy.parent() {
            fs::create_dir_all(parent)?;
        }
        let _ = fs::hard_link(&note.real, &copy);
    }
    if !blocked.is_empty() {
        let shown = |path: &PathBuf| {
            let path = path.strip_prefix(ctx.code_repo).unwrap_or(path);
            path.display().to_string()
        };
        let blocked: Vec<_> = blocked.iter().map(shown).collect();
        eprintln!(
            "{}\n{}",
            "Search won't find these notes, because something Hyprlayer didn't make has their place:"
                .yellow(),
            list_some(&blocked)
        );
    }
    Ok(None)
}
