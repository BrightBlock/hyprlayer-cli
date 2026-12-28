use anyhow::Result;

use crate::agents::{UnreadableEntry, settle_commands};
use crate::cli::{AiReinstallArgs, AiStatusArgs, BundleChoiceArgs, ConfigArgs};
use crate::commands::ai::{install_claude_hook_if_applicable, record_install};
use crate::config::HyprlayerConfig;

pub fn reinstall(args: AiReinstallArgs) -> Result<()> {
    let AiReinstallArgs {
        force,
        version,
        unpin,
        config,
    } = args;
    let config_path = config.path()?;
    let choice = BundleChoiceArgs { version, unpin };
    let flags = format!("{}{}", choice.version_flag()?, config_flag(&config));

    let mut hyprlayer_config = config.load_if_exists()?.unwrap_or_default();

    choice.apply_to(&mut hyprlayer_config)?;

    let desired_version = hyprlayer_config.desired_assets_version().to_string();
    let kept = crate::agents::prune_kept(&mut hyprlayer_config);
    let pinned = hyprlayer_config.agents_pinned_version.as_deref();
    let install = || -> Result<Option<String>> {
        if !force && crate::agents::repair_bundle_set_links(&desired_version, &kept)?.is_some() {
            return Ok(None);
        }
        Ok(crate::agents::install_bundle_set(pinned, &kept, false)?.sha)
    };
    let sha = install().map_err(|mut error| {
        if let Some(entry) = error.downcast_mut::<UnreadableEntry>() {
            entry.settle = settle_commands(&flags);
        }
        error
    })?;
    if !crate::agents::bundle_set_is_installed(&desired_version, &kept) {
        anyhow::bail!(
            "Claude + Codex agent setup is incomplete because an existing path was left untouched. \
             Run 'hyprlayer ai status{flags}' to list the conflicts, then settle each with {}. \
             Settling the last one finishes the install.",
            settle_commands(&flags)
        );
    }
    record_install(&mut hyprlayer_config, &config_path, sha)?;
    install_claude_hook_if_applicable(&hyprlayer_config);
    println!("  Agent files installed successfully.");

    Ok(())
}

impl AiStatusArgs {
    /// The startup repair would undo the install these flags ask about.
    pub fn changes_nothing(&self) -> bool {
        self.read_only || self.choice.is_given()
    }
}

impl BundleChoiceArgs {
    pub fn is_given(&self) -> bool {
        self.unpin || self.version.is_some()
    }

    pub fn apply_to(&self, config: &mut HyprlayerConfig) -> Result<()> {
        apply_pin(config, self.version.as_deref(), self.unpin)
    }

    fn version_flag(&self) -> Result<String> {
        Ok(match &self.version {
            Some(version) => format!(" --version {}", normalize_pin(version)?),
            None if self.unpin => " --unpin".to_string(),
            None => String::new(),
        })
    }

    /// What the next command must repeat. Empty unless a version was asked for.
    pub fn flags(&self, config: &ConfigArgs) -> Result<String> {
        Ok(match self.is_given() {
            true => format!("{}{}", self.version_flag()?, config_flag(config)),
            false => String::new(),
        })
    }
}

fn config_flag(config: &ConfigArgs) -> String {
    let file = config.config_file.as_ref();
    file.map_or(String::new(), |file| format!(" --config-file \"{file}\""))
}

/// Apply `--version` / `--unpin` to the in-memory config, before the install
/// reads `agents_pinned_version` to decide which bundle to fetch.
///
/// Deliberately only in memory: `record_install` or `resolve_conflicts` saves
/// it, and only once that version is fully installed. A pin this binary
/// refuses (`agents::verify_pin_is_supported`) or cannot obtain therefore
/// leaves no trace on disk, rather than persisting a pin whose bundle was
/// never installed and re-attempting it on every startup refresh.
///
/// clap has already rejected the both-flags case (`conflicts_with`), so the
/// two arms here cannot both fire.
fn apply_pin(config: &mut HyprlayerConfig, version: Option<&str>, unpin: bool) -> Result<()> {
    if unpin {
        config.agents_pinned_version = None;
        return Ok(());
    }
    if let Some(version) = version {
        config.agents_pinned_version = Some(normalize_pin(version)?);
    }
    Ok(())
}

/// Accept the version with or without the tag's leading `v`, and store it
/// the way asset names and `desired_assets_version` spell it — bare. A pin
/// of `v1.6.0` would otherwise resolve to `hyprlayer-assets-claude-v1.6.0
/// .tar.gz`, which no release carries, and fall through to the legacy tree.
fn normalize_pin(version: &str) -> Result<String> {
    let trimmed = version.trim().trim_start_matches('v');
    if trimmed.is_empty() {
        anyhow::bail!("--version needs a release version, for example '--version 1.6.0'");
    }
    Ok(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_pinned_to(version: Option<&str>) -> HyprlayerConfig {
        HyprlayerConfig {
            agents_pinned_version: version.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn reinstall_version_flag_sets_the_pin() {
        let mut config = config_pinned_to(None);
        apply_pin(&mut config, Some("1.5.9"), false).unwrap();
        assert_eq!(config.agents_pinned_version.as_deref(), Some("1.5.9"));
        assert_eq!(config.desired_assets_version(), "1.5.9");
    }

    #[test]
    fn reinstall_version_flag_accepts_a_tag_style_version() {
        let mut config = config_pinned_to(None);
        apply_pin(&mut config, Some("v1.6.0-rc.1"), false).unwrap();
        assert_eq!(config.agents_pinned_version.as_deref(), Some("1.6.0-rc.1"));
    }

    #[test]
    fn reinstall_version_flag_rejects_an_empty_version() {
        let mut config = config_pinned_to(None);
        assert!(apply_pin(&mut config, Some("  v "), false).is_err());
        assert!(config.agents_pinned_version.is_none());
    }

    #[test]
    fn reinstall_unpin_clears_the_pin() {
        let mut config = config_pinned_to(Some("1.5.9"));
        apply_pin(&mut config, None, true).unwrap();
        assert!(config.agents_pinned_version.is_none());
        assert_eq!(config.desired_assets_version(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn reinstall_without_pin_flags_leaves_an_existing_pin_alone() {
        let mut config = config_pinned_to(Some("1.5.9"));
        apply_pin(&mut config, None, false).unwrap();
        assert_eq!(config.agents_pinned_version.as_deref(), Some("1.5.9"));
    }
}
