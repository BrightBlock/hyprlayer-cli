use anyhow::Result;
use colored::Colorize;

use crate::cli::AiResolveArgs;
use crate::commands::ai::install_claude_hook_if_applicable;
use crate::config::expand_path;

pub fn resolve(args: AiResolveArgs) -> Result<()> {
    let AiResolveArgs {
        replace,
        keep,
        no_backup,
        json,
        choice,
        config,
    } = args;
    let paths = |given: Vec<String>| given.iter().map(|p| expand_path(p)).collect::<Vec<_>>();
    let (resolution, config) = crate::agents::resolve_conflicts(
        &config.path()?,
        &paths(replace),
        &paths(keep),
        !no_backup,
        &choice,
        &choice.flags(&config)?,
    )?;
    if resolution.installed {
        install_claude_hook_if_applicable(&config);
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&resolution)?);
        return Ok(());
    }
    for replaced in &resolution.replaced {
        match &replaced.backup {
            Some(backup) => println!("  Replaced {} (yours is in {backup})", replaced.path),
            None => println!("  Replaced {}", replaced.path),
        }
    }
    for path in &resolution.kept {
        println!("  Kept {path}");
    }
    let open = resolution.conflicts.iter().filter(|c| !c.kept).count();
    if open > 0 {
        println!("  {} conflicts left", open.to_string().yellow());
    }
    Ok(())
}
