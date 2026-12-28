use anyhow::Result;
use std::fs;
use std::path::Path;

use crate::backends::common::{self, GuardAfter, NotesRoot};
use crate::cli::UninitArgs;
use crate::config::{HyprlayerConfig, get_current_repo_path};

fn remove_from_config(config_path: &Path, repo_key: &str) -> Result<()> {
    let mut config = HyprlayerConfig::load(config_path)?;
    config.thoughts_mut().repo_mappings.remove(repo_key);
    config.save(config_path)?;
    Ok(())
}

pub fn uninit(args: UninitArgs) -> Result<()> {
    let UninitArgs { force, config } = args;
    let current_repo = get_current_repo_path()?;
    super::detect::ensure_cwd_outside_guard(&current_repo, "uninit")?;
    let thoughts_dir = current_repo.join("thoughts");

    let config_path = config.path()?;
    let hyprlayer_config = config.load_if_exists()?;
    let current_repo_str = current_repo.display().to_string();

    let thoughts = hyprlayer_config.as_ref().and_then(|c| c.thoughts.as_ref());
    let is_mapped = thoughts
        .map(|t| t.effective_config_for(&current_repo_str))
        .is_some_and(|e| e.mapped_name.is_some());

    let has_thoughts = fs::symlink_metadata(&thoughts_dir).is_ok();

    // Filesystem backends leave a `thoughts/` directory; Notion/Anytype don't.
    // Treat either as evidence that this repo was set up.
    if !force && !is_mapped && !has_thoughts {
        return Err(anyhow::anyhow!(
            "Thoughts not configured for this repository. Use --force to override."
        ));
    }

    if has_thoughts {
        let roots: Vec<_> = thoughts
            .iter()
            .flat_map(|t| {
                std::iter::once(&t.backend).chain(t.profiles.values().map(|p| &p.backend))
            })
            .filter_map(NotesRoot::of)
            .collect();
        let user = thoughts.map(|t| t.user.as_str());
        let left = common::remove_thoughts(&thoughts_dir, &roots, user)?;
        if !left.kept.is_empty() {
            println!(
                "Kept these, because Hyprlayer can't tell that it made them:\n{}",
                common::list_paths(&left.kept, &current_repo)
            );
        }
        match left.guard {
            Some(GuardAfter::Removed) => println!(
                "Left `/thoughts/` in this repository's info/exclude, because another worktree may need it."
            ),
            Some(GuardAfter::Kept) => println!(
                "Kept `thoughts/.git`, because `thoughts/` may still hold a junction, and Git could delete files through it."
            ),
            None => {}
        }
    }

    if is_mapped && config_path.exists() {
        remove_from_config(&config_path, &current_repo_str)?;
    }

    Ok(())
}
