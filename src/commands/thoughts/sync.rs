use anyhow::Result;

use crate::backends::{self, BackendContext, common};
use crate::cli::SyncArgs;
use crate::config::get_current_repo_path;

use super::detect;

pub fn sync(args: SyncArgs) -> Result<()> {
    let SyncArgs { message, config } = args;

    let hyprlayer_config = config.load()?;
    let thoughts_config = hyprlayer_config.thoughts.as_ref().unwrap();

    let current_repo = get_current_repo_path()?;
    detect::ensure_cwd_outside_thoughts_repo(thoughts_config, &current_repo, "sync")?;
    detect::ensure_cwd_outside_guard(&current_repo, "sync")?;
    let current_repo_str = current_repo.display().to_string();
    let effective = thoughts_config.effective_config_for(&current_repo_str);

    let notes_root = effective.backend.filesystem_content_root();
    let warning = common::protect_existing_junctions(&current_repo, notes_root.as_deref());

    let ctx = BackendContext::new(&current_repo, &effective);
    let backend = backends::for_kind(effective.backend.kind());
    let synced = backend.sync(&ctx, message.as_deref());

    // The desktop app may show only the start, so an error goes first.
    match (synced, warning) {
        (Err(error), Some(warning)) => Err(anyhow::anyhow!("{error:#}\n\n{warning}")),
        (synced, warning) => {
            if let Some(warning) = warning {
                eprintln!("{warning}");
            }
            synced
        }
    }
}
