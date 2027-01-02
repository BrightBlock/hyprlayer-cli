use anyhow::{Context, Result};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::backends::anytype::DEFAULT_ANYTYPE_TOKEN_ENV;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum BackendKind {
    #[default]
    Git,
    Obsidian,
    Notion,
    Anytype,
}

impl BackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            BackendKind::Git => "git",
            BackendKind::Obsidian => "obsidian",
            BackendKind::Notion => "notion",
            BackendKind::Anytype => "anytype",
        }
    }

    /// Local-filesystem backends create `<code_repo>/thoughts/` symlinks and
    /// write markdown to disk. Flat-list backends (notion, anytype) delegate
    /// all I/O to MCP tools the agent invokes.
    pub fn uses_filesystem(self) -> bool {
        matches!(self, BackendKind::Git | BackendKind::Obsidian)
    }
}

impl std::fmt::Display for BackendKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GitConfig {
    pub thoughts_repo: String,
    pub repos_dir: String,
    pub global_dir: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ObsidianConfig {
    pub vault_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vault_subpath: Option<String>,
    pub repos_dir: String,
    pub global_dir: String,
}

impl ObsidianConfig {
    pub fn obsidian_root(&self) -> Option<PathBuf> {
        if self.vault_path.is_empty() {
            return None;
        }
        let vault = expand_path(&self.vault_path);
        Some(
            match self.vault_subpath.as_deref().filter(|s| !s.is_empty()) {
                Some(sub) => vault.join(sub),
                None => vault,
            },
        )
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NotionConfig {
    pub parent_page_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AnytypeConfig {
    pub space_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub type_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_token_env: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum BackendConfig {
    Git(GitConfig),
    Obsidian(ObsidianConfig),
    Notion(NotionConfig),
    Anytype(AnytypeConfig),
}

impl Default for BackendConfig {
    fn default() -> Self {
        BackendConfig::Git(GitConfig::default())
    }
}

impl BackendConfig {
    /// Field by field for one kind. After a switch the whole value counts, or kinds would mix.
    fn merge(&mut self, loaded: &Self, ours: &Self) {
        match (self, loaded, ours) {
            (Self::Git(saved), Self::Git(loaded), Self::Git(ours)) => saved.merge(loaded, ours),
            (Self::Obsidian(saved), Self::Obsidian(loaded), Self::Obsidian(ours)) => {
                saved.merge(loaded, ours)
            }
            (Self::Notion(saved), Self::Notion(loaded), Self::Notion(ours)) => {
                saved.merge(loaded, ours)
            }
            (Self::Anytype(saved), Self::Anytype(loaded), Self::Anytype(ours)) => {
                saved.merge(loaded, ours)
            }
            (saved, loaded, ours) => merge_value(saved, loaded, ours),
        }
    }

    pub fn kind(&self) -> BackendKind {
        match self {
            BackendConfig::Git(_) => BackendKind::Git,
            BackendConfig::Obsidian(_) => BackendKind::Obsidian,
            BackendConfig::Notion(_) => BackendKind::Notion,
            BackendConfig::Anytype(_) => BackendKind::Anytype,
        }
    }

    pub fn as_git(&self) -> Option<&GitConfig> {
        if let Self::Git(c) = self {
            Some(c)
        } else {
            None
        }
    }

    pub fn as_obsidian(&self) -> Option<&ObsidianConfig> {
        if let Self::Obsidian(c) = self {
            Some(c)
        } else {
            None
        }
    }

    pub fn as_notion(&self) -> Option<&NotionConfig> {
        if let Self::Notion(c) = self {
            Some(c)
        } else {
            None
        }
    }

    pub fn as_anytype(&self) -> Option<&AnytypeConfig> {
        if let Self::Anytype(c) = self {
            Some(c)
        } else {
            None
        }
    }

    pub fn as_notion_mut(&mut self) -> Option<&mut NotionConfig> {
        if let Self::Notion(c) = self {
            Some(c)
        } else {
            None
        }
    }

    pub fn as_anytype_mut(&mut self) -> Option<&mut AnytypeConfig> {
        if let Self::Anytype(c) = self {
            Some(c)
        } else {
            None
        }
    }

    pub fn require_git(&self) -> Result<&GitConfig> {
        self.as_git()
            .ok_or_else(|| dispatch_mismatch(BackendKind::Git, self.kind()))
    }

    pub fn require_obsidian(&self) -> Result<&ObsidianConfig> {
        self.as_obsidian()
            .ok_or_else(|| dispatch_mismatch(BackendKind::Obsidian, self.kind()))
    }

    pub fn require_notion(&self) -> Result<&NotionConfig> {
        self.as_notion()
            .ok_or_else(|| dispatch_mismatch(BackendKind::Notion, self.kind()))
    }

    pub fn require_anytype(&self) -> Result<&AnytypeConfig> {
        self.as_anytype()
            .ok_or_else(|| dispatch_mismatch(BackendKind::Anytype, self.kind()))
    }

    pub fn require_notion_mut(&mut self, action: &str) -> Result<&mut NotionConfig> {
        let actual = self.kind();
        self.as_notion_mut().ok_or_else(|| {
            anyhow::anyhow!("Active backend is '{actual}', but {action} is only valid for notion")
        })
    }

    pub fn require_anytype_mut(&mut self, action: &str) -> Result<&mut AnytypeConfig> {
        let actual = self.kind();
        self.as_anytype_mut().ok_or_else(|| {
            anyhow::anyhow!("Active backend is '{actual}', but {action} is only valid for anytype")
        })
    }

    /// Filesystem-backed backends expose a `repos_dir` for laying out the
    /// on-disk thoughts tree. Notion and Anytype have no such concept.
    pub fn filesystem_repos_dir(&self) -> Option<&str> {
        match self {
            BackendConfig::Git(g) => Some(&g.repos_dir),
            BackendConfig::Obsidian(o) => Some(&o.repos_dir),
            BackendConfig::Notion(_) | BackendConfig::Anytype(_) => None,
        }
    }

    pub fn filesystem_global_dir(&self) -> Option<&str> {
        match self {
            BackendConfig::Git(g) => Some(&g.global_dir),
            BackendConfig::Obsidian(o) => Some(&o.global_dir),
            BackendConfig::Notion(_) | BackendConfig::Anytype(_) => None,
        }
    }

    /// The on-disk path of a git-checkout thoughts repo. Used by telemetry
    /// org-config auto-pull to discover a GitHub remote. Git backend only —
    /// Obsidian / Notion / Anytype users use `hyprlayer telemetry config
    /// --api-key` for manual override.
    pub fn thoughts_repo_path(&self) -> Option<PathBuf> {
        // Git is the only filesystem backend that's also a "repo path";
        // delegate so the path expansion lives in exactly one place.
        match self {
            BackendConfig::Git(_) => self.filesystem_content_root(),
            _ => None,
        }
    }

    /// On-disk root of a filesystem-backed thoughts store: the git checkout
    /// for `Git`, the resolved vault+subpath for `Obsidian`. `None` for
    /// Notion/Anytype, which materialize no local tree.
    pub fn filesystem_content_root(&self) -> Option<PathBuf> {
        match self {
            BackendConfig::Git(g) if !g.thoughts_repo.is_empty() => {
                Some(expand_path(&g.thoughts_repo))
            }
            BackendConfig::Obsidian(o) => o.obsidian_root(),
            _ => None,
        }
    }
}

impl GitConfig {
    fn merge(&mut self, loaded: &Self, ours: &Self) {
        let Self {
            thoughts_repo,
            repos_dir,
            global_dir,
        } = ours;
        merge_value(
            &mut self.thoughts_repo,
            &loaded.thoughts_repo,
            thoughts_repo,
        );
        merge_value(&mut self.repos_dir, &loaded.repos_dir, repos_dir);
        merge_value(&mut self.global_dir, &loaded.global_dir, global_dir);
    }
}

impl ObsidianConfig {
    fn merge(&mut self, loaded: &Self, ours: &Self) {
        let Self {
            vault_path,
            vault_subpath,
            repos_dir,
            global_dir,
        } = ours;
        merge_value(&mut self.vault_path, &loaded.vault_path, vault_path);
        merge_value(
            &mut self.vault_subpath,
            &loaded.vault_subpath,
            vault_subpath,
        );
        merge_value(&mut self.repos_dir, &loaded.repos_dir, repos_dir);
        merge_value(&mut self.global_dir, &loaded.global_dir, global_dir);
    }
}

impl NotionConfig {
    fn merge(&mut self, loaded: &Self, ours: &Self) {
        let Self {
            parent_page_id,
            database_id,
        } = ours;
        merge_value(
            &mut self.parent_page_id,
            &loaded.parent_page_id,
            parent_page_id,
        );
        merge_value(&mut self.database_id, &loaded.database_id, database_id);
    }
}

impl AnytypeConfig {
    fn merge(&mut self, loaded: &Self, ours: &Self) {
        let Self {
            space_id,
            type_id,
            api_token_env,
        } = ours;
        merge_value(&mut self.space_id, &loaded.space_id, space_id);
        merge_value(&mut self.type_id, &loaded.type_id, type_id);
        // `thoughts init` fills in the default only where no name was chosen.
        let is_fallback = loaded.api_token_env.is_none()
            && api_token_env.as_deref() == Some(DEFAULT_ANYTYPE_TOKEN_ENV);
        if self.api_token_env.is_none() || !is_fallback {
            merge_value(
                &mut self.api_token_env,
                &loaded.api_token_env,
                api_token_env,
            );
        }
    }
}

fn dispatch_mismatch(expected: BackendKind, actual: BackendKind) -> anyhow::Error {
    anyhow::anyhow!("{expected} backend dispatched on {actual} config")
}

/// Write `bytes` to `path` via `secure_fs::open_secure` — config tempfiles
/// hold `api_key`, `device_salt`, and `installation_id`, so they need
/// 0600 + `O_NOFOLLOW` protection before the atomic rename.
fn write_secure(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = crate::secure_fs::open_secure(path, |o| {
        o.write(true).create(true).truncate(true);
    })?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Held only to read, merge and write. `None` where files can't be locked,
/// as on some network drives.
pub fn lock_file(config_path: &Path) -> Option<fs::File> {
    let lock_path = sibling(config_path, ".", ".lock");
    let lock = crate::secure_fs::open_secure(&lock_path, |o| {
        o.read(true).write(true).create(true).truncate(false);
    })
    .ok()?;
    lock.lock_exclusive().ok()?;
    Some(lock)
}

fn sibling(config_path: &Path, prefix: &str, suffix: &str) -> PathBuf {
    let mut name = std::ffi::OsString::from(prefix);
    name.push(config_path.file_name().unwrap_or("config.json".as_ref()));
    name.push(suffix);
    config_path.with_file_name(name)
}

/// Readers take no lock, so they must never see half a file.
pub fn write_atomic(config_path: &Path, json: &str) -> Result<()> {
    let tmp_path = sibling(config_path, "", &format!(".tmp.{}", std::process::id()));
    if let Err(e) = write_secure(&tmp_path, json.as_bytes()) {
        let _ = fs::remove_file(&tmp_path);
        return Err(anyhow::Error::new(e).context(format!(
            "Failed to write config tempfile: {}",
            tmp_path.display()
        )));
    }
    if let Err(e) = fs::rename(&tmp_path, config_path) {
        // A failed rename leaves the tempfile behind; clear it so
        // repeated startup checks don't accumulate stale `<name>.tmp.<pid>`
        // siblings in the config directory.
        let _ = fs::remove_file(&tmp_path);
        return Err(anyhow::Error::new(e).context(format!(
            "Failed to atomically rename {} -> {}",
            tmp_path.display(),
            config_path.display()
        )));
    }
    Ok(())
}

#[derive(Debug)]
struct UnknownVersion(u32);

impl std::fmt::Display for UnknownVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Unknown config version: {}", self.0)
    }
}

impl std::error::Error for UnknownVersion {}

fn merge_value<T: PartialEq + Clone>(saved: &mut T, loaded: &T, ours: &T) {
    if ours != loaded {
        *saved = ours.clone();
    }
}

fn merge_entries<T: PartialEq + Clone>(
    saved: &mut HashMap<String, T>,
    loaded: &HashMap<String, T>,
    ours: &HashMap<String, T>,
    merge: impl Fn(&mut T, &T, &T),
) {
    saved.retain(|key, _| ours.contains_key(key) || !loaded.contains_key(key));
    for (key, value) in ours {
        let before = loaded.get(key);
        if before == Some(value) {
            continue;
        }
        match (saved.get_mut(key), before) {
            (Some(saved), Some(before)) => merge(saved, before, value),
            _ => {
                saved.insert(key.clone(), value.clone());
            }
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProfileConfig {
    pub backend: BackendConfig,
}

impl ProfileConfig {
    fn merge(&mut self, loaded: &Self, ours: &Self) {
        let Self { backend } = ours;
        self.backend.merge(&loaded.backend, backend);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum RepoMapping {
    String(String),
    Object {
        repo: String,
        profile: Option<String>,
    },
}

impl RepoMapping {
    pub fn repo(&self) -> &str {
        match self {
            RepoMapping::String(s) => s,
            RepoMapping::Object { repo, .. } => repo,
        }
    }

    pub fn profile(&self) -> Option<&str> {
        match self {
            RepoMapping::String(_) => None,
            RepoMapping::Object { profile, .. } => profile.as_deref(),
        }
    }

    pub fn new(mapped_name: &str, profile: &Option<String>) -> Self {
        match profile {
            Some(name) => RepoMapping::Object {
                repo: mapped_name.to_string(),
                profile: Some(name.clone()),
            },
            None => RepoMapping::String(mapped_name.to_string()),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ThoughtsConfig {
    pub user: String,
    #[serde(default)]
    pub backend: BackendConfig,
    #[serde(default)]
    pub repo_mappings: HashMap<String, RepoMapping>,
    #[serde(default)]
    pub profiles: HashMap<String, ProfileConfig>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum TelemetryMode {
    #[default]
    Off,
    Anonymous,
    Identified,
}

impl std::fmt::Display for TelemetryMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            TelemetryMode::Off => "off",
            TelemetryMode::Anonymous => "anonymous",
            TelemetryMode::Identified => "identified",
        })
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum KeySource {
    #[default]
    Default,
    Github,
    Manual,
}

impl std::fmt::Display for KeySource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            KeySource::Default => "default",
            KeySource::Github => "github",
            KeySource::Manual => "manual",
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetryConfig {
    #[serde(default)]
    pub mode: TelemetryMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_salt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default)]
    pub api_key_source: KeySource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_id: Option<String>,
    #[serde(default)]
    pub last_flush: u64,
    #[serde(default)]
    pub last_config_refresh: u64,
    /// Unix-time anchor for the all-backends discovery walk's 24h throttle.
    #[serde(default)]
    pub last_enrollment_check: u64,
    /// Set by `telemetry hook uninstall` so hyprlayer stops re-adding the Stop hook.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hook_opt_out: bool,
}

impl TelemetryConfig {
    /// Telemetry can record events when the user has opted in and an
    /// installation_id has been provisioned.
    pub fn is_recording(&self) -> bool {
        self.mode != TelemetryMode::Off && self.installation_id.is_some()
    }

    /// True when an org-managed PostHog key is cached. Latches on the
    /// cached source/key, not on `mode`, so a manual `mode` edit still
    /// reads as locked and the startup pass re-enforces. Release path
    /// is `telemetry config --refresh`.
    pub fn is_locked(&self) -> bool {
        self.api_key_source == KeySource::Github && self.api_key.is_some()
    }

    pub fn locked_error(&self) -> anyhow::Error {
        let org = self
            .org_id
            .as_deref()
            .map(|o| format!(" by `{o}`"))
            .unwrap_or_default();
        crate::telemetry::lifecycle::LockedError(format!(
            "telemetry is enabled{org} through organization-managed settings and \
             cannot be disabled."
        ))
        .into()
    }

    /// The values that belong together, so they are saved together.
    fn policy(&self) -> (TelemetryMode, KeySource, Option<&str>, Option<&str>) {
        (
            self.mode,
            self.api_key_source,
            self.api_key.as_deref(),
            self.org_id.as_deref(),
        )
    }

    pub fn has_opted_out(&self) -> bool {
        self.mode == TelemetryMode::Off && self.installation_id.is_some()
    }

    /// Takes what `ours` changed since it was `loaded`.
    fn merge(&mut self, loaded: &Self, ours: &Self) {
        // Without `..`, so a new field can't be forgotten here.
        let Self {
            mode,
            installation_id,
            device_salt,
            api_key,
            api_key_source,
            org_id,
            last_flush,
            last_config_refresh,
            last_enrollment_check,
            hook_opt_out,
        } = ours;
        if !self.outranks(loaded, ours) {
            self.mode = *mode;
            self.api_key.clone_from(api_key);
            self.api_key_source = *api_key_source;
            self.org_id.clone_from(org_id);
        }
        // The first identity stays, or this machine would count as two.
        if *installation_id != loaded.installation_id && self.installation_id.is_none() {
            self.installation_id.clone_from(installation_id);
        }
        if *device_salt != loaded.device_salt && self.device_salt.is_none() {
            self.device_salt.clone_from(device_salt);
        }
        merge_value(&mut self.last_flush, &loaded.last_flush, last_flush);
        merge_value(
            &mut self.last_config_refresh,
            &loaded.last_config_refresh,
            last_config_refresh,
        );
        merge_value(
            &mut self.last_enrollment_check,
            &loaded.last_enrollment_check,
            last_enrollment_check,
        );
        merge_value(&mut self.hook_opt_out, &loaded.hook_opt_out, hook_opt_out);
    }

    /// Whether the saved policy stays as it is, whatever `ours` says.
    fn outranks(&self, loaded: &Self, ours: &Self) -> bool {
        if ours.policy() == loaded.policy() {
            return true;
        }
        if self.policy() == loaded.policy() && self.installation_id == loaded.installation_id {
            return false;
        }
        if ours.is_locked() {
            // Only a key read from GitHub meanwhile can replace or restore a lock.
            let same_key = loaded.is_locked() && ours.api_key == loaded.api_key;
            let weaker = self.is_locked() && ours.mode != TelemetryMode::Identified;
            return same_key || weaker;
        }
        if self.is_locked() {
            // `--refresh` releases only the key it asked about.
            return !loaded.is_locked() || self.api_key != loaded.api_key;
        }
        let enrolled_meanwhile = loaded.installation_id.is_none() && self.installation_id.is_some();
        enrolled_meanwhile || (self.has_opted_out() && !loaded.has_opted_out())
    }

    /// Provision installation_id and device_salt on first opt-in. Idempotent
    /// — subsequent calls preserve existing values, so `telemetry off`
    /// followed by `on` keeps the same identity.
    pub fn ensure_ids<F: FnOnce() -> String>(&mut self, gen_salt: F) {
        if self.installation_id.is_none() {
            self.installation_id = Some(uuid::Uuid::new_v4().to_string());
        }
        if self.device_salt.is_none() {
            self.device_salt = Some(gen_salt());
        }
    }
}

/// Effective configuration for a specific repository
#[derive(Debug, Clone)]
pub struct EffectiveConfig {
    pub user: String,
    pub backend: BackendConfig,
    pub profile_name: Option<String>,
    pub mapped_name: Option<String>,
}

impl ThoughtsConfig {
    /// Takes what `ours` changed since it was `loaded`.
    fn merge(&mut self, loaded: &Self, ours: &Self) {
        let Self {
            user,
            backend,
            repo_mappings,
            profiles,
        } = ours;
        merge_value(&mut self.user, &loaded.user, user);
        self.backend.merge(&loaded.backend, backend);
        merge_entries(
            &mut self.repo_mappings,
            &loaded.repo_mappings,
            repo_mappings,
            |saved, _, ours| *saved = ours.clone(),
        );
        merge_entries(
            &mut self.profiles,
            &loaded.profiles,
            profiles,
            ProfileConfig::merge,
        );
        // `profile delete` would have refused, had it seen the new mapping.
        for (repo, mapping) in repo_mappings {
            if loaded.repo_mappings.get(repo) != Some(mapping)
                && let Some(name) = mapping.profile()
                && let Some(profile) = profiles.get(name)
            {
                self.profiles
                    .entry(name.to_string())
                    .or_insert_with(|| profile.clone());
            }
        }
    }

    pub fn is_thoughts_configured(&self) -> bool {
        if self.user.is_empty() {
            return false;
        }
        match &self.backend {
            BackendConfig::Git(g) => {
                !g.thoughts_repo.is_empty() && !g.repos_dir.is_empty() && !g.global_dir.is_empty()
            }
            BackendConfig::Obsidian(o) => {
                !o.vault_path.is_empty() && !o.repos_dir.is_empty() && !o.global_dir.is_empty()
            }
            BackendConfig::Notion(n) => !n.parent_page_id.is_empty(),
            BackendConfig::Anytype(a) => !a.space_id.is_empty(),
        }
    }

    pub fn validate_profile(&self, profile: &Option<String>) -> Result<()> {
        if let Some(name) = profile
            && !self.profiles.contains_key(name)
        {
            return Err(anyhow::anyhow!("Profile \"{}\" does not exist", name));
        }
        Ok(())
    }

    /// Resolve the effective profile entry — the named profile if mapped, or
    /// the top-level backend config wrapped as a synthetic ProfileConfig.
    pub fn resolve_dirs(&self, profile: &Option<String>) -> ProfileConfig {
        profile
            .as_ref()
            .and_then(|name| self.profiles.get(name))
            .cloned()
            .unwrap_or(ProfileConfig {
                backend: self.backend.clone(),
            })
    }

    pub fn find_orphaned_mappings(&self) -> Vec<String> {
        self.repo_mappings
            .keys()
            .filter(|path| !Path::new(path).is_dir())
            .cloned()
            .collect()
    }

    pub fn remove_mappings(&mut self, paths: &[String]) {
        for path in paths {
            self.repo_mappings.remove(path);
        }
    }

    /// Mutable counterpart to `effective_config_for`'s backend resolution:
    /// returns `&mut` the backend for the profile this repo is mapped to,
    /// or `&mut self.backend` when there's no mapping.
    pub fn active_backend_mut(&mut self, repo_path: &str) -> Result<&mut BackendConfig> {
        let profile_name = self
            .repo_mappings
            .get(repo_path)
            .and_then(|m| m.profile())
            .map(|s| s.to_string());

        match profile_name {
            Some(name) => {
                let profile = self.profiles.get_mut(&name).ok_or_else(|| {
                    anyhow::anyhow!(
                        "Profile \"{}\" referenced by repo mapping does not exist",
                        name
                    )
                })?;
                Ok(&mut profile.backend)
            }
            None => Ok(&mut self.backend),
        }
    }

    pub fn effective_config_for(&self, repo_path: &str) -> EffectiveConfig {
        let mapping = self.repo_mappings.get(repo_path);

        let profile_name = mapping
            .and_then(|m| m.profile())
            .filter(|name| self.profiles.contains_key(*name))
            .map(|s| s.to_string());

        let backend = profile_name
            .as_ref()
            .and_then(|n| self.profiles.get(n))
            .map(|p| p.backend.clone())
            .unwrap_or_else(|| self.backend.clone());

        EffectiveConfig {
            user: self.user.clone(),
            backend,
            profile_name,
            mapped_name: mapping.map(|m| m.repo().to_string()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HyprlayerConfig {
    #[serde(default)]
    pub version: Option<u32>,
    #[serde(default)]
    pub last_version_check: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_agent_check: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents_installed_sha: Option<String>,
    /// Assets bundle version the last install resolved to — the pin when one
    /// was set, otherwise the binary's own version. It records what the
    /// install was *for*, rather than a repository revision.
    ///
    /// `None` on a config written before 1.6.0, which is what makes the
    /// first 1.6.0 run install once and then settle (see
    /// `assets_need_refresh`). The bundle that actually landed is recorded
    /// in the central generation manifests, not here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents_installed_version: Option<String>,
    /// Explicit assets version pin. Takes precedence over the binary's own
    /// version and survives binary upgrades, so a bundle that regressed can
    /// be held back until it is fixed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents_pinned_version: Option<String>,
    /// Paths where the person chose their own file over Hyprlayer's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents_kept: Vec<String>,
    #[serde(default)]
    pub disable_update_check: bool,
    /// Enables silent startup auto-update for direct-swap install methods.
    #[serde(default)]
    pub auto_update: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thoughts: Option<ThoughtsConfig>,
    #[serde(default)]
    pub telemetry: TelemetryConfig,
    /// The config as last read or saved, which tells `save` what changed since.
    #[serde(skip)]
    pub loaded: Option<Box<HyprlayerConfig>>,
}

impl Default for HyprlayerConfig {
    fn default() -> Self {
        Self {
            version: Some(4),
            last_version_check: None,
            last_agent_check: None,
            agents_installed_sha: None,
            agents_installed_version: None,
            agents_pinned_version: None,
            agents_kept: Vec::new(),
            disable_update_check: false,
            auto_update: false,
            thoughts: None,
            telemetry: TelemetryConfig::default(),
            loaded: None,
        }
    }
}

/// V1 config shape for migration -- the old ThoughtsConfig with all fields
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct V1ThoughtsConfig {
    #[serde(default)]
    thoughts_repo: String,
    #[serde(default)]
    repos_dir: String,
    #[serde(default)]
    global_dir: String,
    #[serde(default)]
    user: String,
    #[serde(default)]
    repo_mappings: HashMap<String, RepoMapping>,
    #[serde(default)]
    profiles: HashMap<String, V2ProfileConfig>,
    #[serde(default)]
    last_version_check: Option<i64>,
    #[serde(default)]
    disable_update_check: bool,
}

#[derive(Debug, Deserialize)]
struct V1ConfigFile {
    thoughts: Option<V1ThoughtsConfig>,
}

/// V2 backend settings — flat union of all fields. Used only by the v2→v3
/// migration path.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct V2BackendSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vault_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vault_subpath: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_page_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    database_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    space_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    type_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    api_token_env: Option<String>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct V2ProfileConfig {
    #[serde(default)]
    thoughts_repo: String,
    #[serde(default)]
    repos_dir: String,
    #[serde(default)]
    global_dir: String,
    #[serde(default)]
    backend: BackendKind,
    #[serde(default)]
    backend_settings: V2BackendSettings,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct V2ThoughtsConfig {
    #[serde(default)]
    thoughts_repo: String,
    #[serde(default)]
    repos_dir: String,
    #[serde(default)]
    global_dir: String,
    #[serde(default)]
    user: String,
    #[serde(default)]
    backend: BackendKind,
    #[serde(default)]
    backend_settings: V2BackendSettings,
    #[serde(default)]
    repo_mappings: HashMap<String, RepoMapping>,
    #[serde(default)]
    profiles: HashMap<String, V2ProfileConfig>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct V2HyprlayerConfig {
    #[serde(default)]
    version: Option<u32>,
    #[serde(default)]
    last_version_check: Option<i64>,
    #[serde(default)]
    last_agent_check: Option<i64>,
    #[serde(default)]
    agents_installed_sha: Option<String>,
    #[serde(default)]
    disable_update_check: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thoughts: Option<V2ThoughtsConfig>,
}

#[derive(Deserialize)]
struct VersionPeek {
    #[serde(default)]
    version: Option<u32>,
}

impl HyprlayerConfig {
    /// Load config from a file path, auto-migrating older shapes to v4.
    pub fn load(config_path: &Path) -> Result<Self> {
        let (cfg, migrated) = Self::read(config_path)?;
        if !migrated {
            return Ok(cfg);
        }
        Ok(cfg.merge_into_file(config_path)?.remembered())
    }

    /// `load` without writing a migrated config back.
    pub fn read(config_path: &Path) -> Result<(Self, bool)> {
        let content = fs::read_to_string(config_path)
            .with_context(|| format!("Failed to read config file: {}", config_path.display()))?;
        let (cfg, migrated) = Self::parse(&content)?;
        Ok((cfg.remembered(), migrated))
    }

    fn remembered(mut self) -> Self {
        self.loaded = None;
        self.loaded = Some(Box::new(self.clone()));
        self
    }

    fn parse(content: &str) -> Result<(Self, bool)> {
        let peek: VersionPeek =
            serde_json::from_str(content).with_context(|| "Failed to parse config file")?;
        let version = peek.version.unwrap_or(0);

        let cfg = match version {
            0 | 1 => {
                let v2 = Self::migrate_v1(content)?;
                let v3 = Self::migrate_v2(&serde_json::to_string(&v2)?)?;
                Self::migrate_v3(v3)
            }
            2 => {
                let v3 = Self::migrate_v2(content)?;
                Self::migrate_v3(v3)
            }
            3 => {
                let v3: HyprlayerConfig = serde_json::from_str(content)
                    .with_context(|| "Failed to parse v3 config file")?;
                Self::migrate_v3(v3)
            }
            4 => serde_json::from_str(content).with_context(|| "Failed to parse v4 config file")?,
            v => return Err(UnknownVersion(v).into()),
        };

        Ok((cfg, version != 4))
    }

    /// Saves what this process changed since it read or saved the config, and
    /// takes over what other commands saved meanwhile, except in `thoughts`:
    /// the running command goes on with the notes setup it chose.
    pub fn save(&mut self, config_path: &Path) -> Result<()> {
        let merged = self.merge_into_file(config_path)?;
        let thoughts = self.thoughts.take();
        *self = Self { thoughts, ..merged }.remembered();
        Ok(())
    }

    /// `save` for a telemetry choice, which fails if an organization locked it meanwhile.
    pub fn save_unless_locked(&mut self, config_path: &Path) -> Result<()> {
        let chosen = self.telemetry.clone();
        self.save(config_path)?;
        if self.telemetry.is_locked() && self.telemetry.policy() != chosen.policy() {
            return Err(self.telemetry.locked_error());
        }
        Ok(())
    }

    fn merge_into_file(&self, config_path: &Path) -> Result<Self> {
        if let Some(parent) = config_path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("Failed to create config directory: {}", parent.display())
            })?;
        }
        let _lock = lock_file(config_path);
        let merged = match fs::read_to_string(config_path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => self.clone(),
            content => {
                let parsed = content
                    .map_err(anyhow::Error::from)
                    .and_then(|content| Self::parse(&content));
                let (mut saved, _) = parsed.map_err(|e| unreadable(config_path, e))?;
                saved.merge(self);
                saved
            }
        };
        write_atomic(config_path, &serde_json::to_string_pretty(&merged)?)?;
        Ok(merged)
    }

    /// Takes what `ours` changed since it was loaded.
    fn merge(&mut self, ours: &Self) {
        let nothing = Self::default();
        let loaded = ours.loaded.as_deref().unwrap_or(&nothing);
        // Without `..`, so a new field can't be forgotten here.
        let Self {
            version: _,
            last_version_check,
            last_agent_check,
            agents_installed_sha,
            agents_installed_version,
            agents_pinned_version,
            agents_kept,
            disable_update_check,
            auto_update,
            thoughts,
            telemetry,
            loaded: _,
        } = ours;
        merge_value(
            &mut self.last_version_check,
            &loaded.last_version_check,
            last_version_check,
        );
        merge_value(
            &mut self.last_agent_check,
            &loaded.last_agent_check,
            last_agent_check,
        );
        merge_value(
            &mut self.agents_installed_sha,
            &loaded.agents_installed_sha,
            agents_installed_sha,
        );
        merge_value(
            &mut self.agents_installed_version,
            &loaded.agents_installed_version,
            agents_installed_version,
        );
        merge_value(
            &mut self.agents_pinned_version,
            &loaded.agents_pinned_version,
            agents_pinned_version,
        );
        merge_value(&mut self.agents_kept, &loaded.agents_kept, agents_kept);
        merge_value(
            &mut self.disable_update_check,
            &loaded.disable_update_check,
            disable_update_check,
        );
        merge_value(&mut self.auto_update, &loaded.auto_update, auto_update);
        match (&mut self.thoughts, thoughts) {
            (Some(saved), Some(ours)) => {
                let before = loaded.thoughts.clone().unwrap_or_default();
                saved.merge(&before, ours);
            }
            (saved, ours) => merge_value(saved, &loaded.thoughts, ours),
        }
        self.telemetry.merge(&loaded.telemetry, telemetry);
    }

    pub fn thoughts_mut(&mut self) -> &mut ThoughtsConfig {
        self.thoughts.get_or_insert_with(ThoughtsConfig::default)
    }

    /// The assets bundle version this config should be running: the pin when
    /// one is set, otherwise the binary's own version.
    pub fn desired_assets_version(&self) -> &str {
        crate::agents::resolve_assets_version(self.agents_pinned_version.as_deref())
    }

    /// Whether the recorded assets differ from the desired ones, and an
    /// install is therefore due.
    ///
    /// Pure: freshness is a string comparison against what the last install
    /// recorded, so the settled case costs no network I/O at all. A config
    /// written before 1.6.0 carries only `agents_installed_sha` and so reads
    /// as unknown here — exactly one install, after which
    /// `record_assets_version` makes this `false` and keeps it there.
    pub fn assets_need_refresh(&self) -> bool {
        crate::version::should_reinstall(
            self.agents_installed_version.as_deref(),
            self.desired_assets_version(),
        )
    }

    /// Record that an install for `version` completed.
    ///
    /// Clearing `last_agent_check` is load-bearing: with freshness decided by
    /// version rather than by a timer, that anchor is only a backoff for a
    /// refresh that *failed*, and leaving it set would make the next binary
    /// upgrade wait out the 24h window before picking up its own bundle.
    pub fn record_assets_version(&mut self, version: &str) {
        self.agents_installed_version = Some(version.to_string());
        self.last_agent_check = None;
    }

    /// Migrate a v1 config (no version field) to a v2-shaped intermediate
    /// representation. The result is fed straight into `migrate_v2` to land
    /// on the live v3 shape — v1 is never deserialized into the live types.
    fn migrate_v1(content: &str) -> Result<V2HyprlayerConfig> {
        let v1: V1ConfigFile =
            serde_json::from_str(content).with_context(|| "Failed to parse v1 config")?;

        let Some(old) = v1.thoughts else {
            return Ok(V2HyprlayerConfig {
                version: Some(2),
                ..Default::default()
            });
        };

        let thoughts = V2ThoughtsConfig {
            thoughts_repo: old.thoughts_repo,
            repos_dir: old.repos_dir,
            global_dir: old.global_dir,
            user: old.user,
            backend: BackendKind::default(),
            backend_settings: V2BackendSettings::default(),
            repo_mappings: old.repo_mappings,
            profiles: old.profiles,
        };

        Ok(V2HyprlayerConfig {
            version: Some(2),
            last_version_check: old.last_version_check,
            last_agent_check: None,
            agents_installed_sha: None,
            disable_update_check: old.disable_update_check,
            thoughts: Some(thoughts),
        })
    }

    /// Migrate a v2-shaped JSON document to the v3 tagged-enum shape. The
    /// input is parsed via the `V2*` shadow types so the live `BackendConfig`
    /// is constructed via `build_v3_backend`, which also discards stale dead
    /// fields (e.g. `apiTokenEnv` left over from a prior backend).
    fn migrate_v2(content: &str) -> Result<HyprlayerConfig> {
        let v2: V2HyprlayerConfig =
            serde_json::from_str(content).with_context(|| "Failed to parse v2 config")?;

        let thoughts = v2.thoughts.map(|t| ThoughtsConfig {
            user: t.user,
            backend: build_v3_backend(
                t.backend,
                &t.backend_settings,
                &t.thoughts_repo,
                &t.repos_dir,
                &t.global_dir,
            ),
            repo_mappings: t.repo_mappings,
            profiles: t
                .profiles
                .into_iter()
                .map(|(k, p)| {
                    (
                        k,
                        ProfileConfig {
                            backend: build_v3_backend(
                                p.backend,
                                &p.backend_settings,
                                &p.thoughts_repo,
                                &p.repos_dir,
                                &p.global_dir,
                            ),
                        },
                    )
                })
                .collect(),
        });

        Ok(HyprlayerConfig {
            version: Some(3),
            last_version_check: v2.last_version_check,
            last_agent_check: v2.last_agent_check,
            agents_installed_sha: v2.agents_installed_sha,
            // v2 predates versioned bundles, so there is nothing to carry
            // over: the first 1.6.0 run treats this as unknown and installs.
            agents_installed_version: None,
            agents_pinned_version: None,
            agents_kept: Vec::new(),
            disable_update_check: v2.disable_update_check,
            auto_update: false,
            thoughts,
            telemetry: TelemetryConfig::default(),
            loaded: None,
        })
    }

    /// v3 → v4: purely additive. The on-disk shape gains a `telemetry`
    /// section initialized to `default-off`. All other fields preserved.
    fn migrate_v3(mut cfg: HyprlayerConfig) -> HyprlayerConfig {
        cfg.version = Some(4);
        cfg
    }
}

fn unreadable(config_path: &Path, error: anyhow::Error) -> anyhow::Error {
    let advice = if error.is::<UnknownVersion>() {
        "It is from a newer version of Hyprlayer. To update, run:\n    hyprlayer self-update"
    } else {
        "Repair or remove that file, then run the command again."
    };
    anyhow::anyhow!(
        "{} was not changed, because it can't be read: {error:#}.\n\n{advice}",
        config_path.display()
    )
}

fn build_v3_backend(
    kind: BackendKind,
    s: &V2BackendSettings,
    thoughts_repo: &str,
    repos_dir: &str,
    global_dir: &str,
) -> BackendConfig {
    match kind {
        BackendKind::Git => BackendConfig::Git(GitConfig {
            thoughts_repo: thoughts_repo.to_string(),
            repos_dir: repos_dir.to_string(),
            global_dir: global_dir.to_string(),
        }),
        BackendKind::Obsidian => BackendConfig::Obsidian(ObsidianConfig {
            vault_path: s.vault_path.clone().unwrap_or_default(),
            vault_subpath: s.vault_subpath.clone(),
            repos_dir: repos_dir.to_string(),
            global_dir: global_dir.to_string(),
        }),
        BackendKind::Notion => BackendConfig::Notion(NotionConfig {
            parent_page_id: s.parent_page_id.clone().unwrap_or_default(),
            database_id: s.database_id.clone(),
        }),
        BackendKind::Anytype => BackendConfig::Anytype(AnytypeConfig {
            space_id: s.space_id.clone().unwrap_or_default(),
            type_id: s.type_id.clone(),
            api_token_env: s.api_token_env.clone(),
        }),
    }
}

pub fn get_default_config_path() -> anyhow::Result<PathBuf> {
    let config_dir = crate::paths::config_dir()
        .ok_or_else(|| anyhow::anyhow!("Could not determine config directory"))?;
    Ok(config_dir.join("hyprlayer").join("config.json"))
}

pub fn get_default_thoughts_repo() -> anyhow::Result<PathBuf> {
    let home_dir = crate::paths::home_dir()
        .ok_or_else(|| anyhow::anyhow!("Could not determine home directory"))?;
    Ok(home_dir.join("thoughts"))
}

pub fn expand_path(path: &str) -> PathBuf {
    let expanded = shellexpand::tilde_with_context(path, || {
        crate::paths::home_dir().and_then(|h| h.into_os_string().into_string().ok())
    });
    PathBuf::from(expanded.as_ref())
}

pub fn get_current_repo_path() -> anyhow::Result<PathBuf> {
    std::env::current_dir().map_err(|e| anyhow::anyhow!("Could not get current directory: {}", e))
}

pub fn get_repo_name_from_path(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unnamed_repo")
        .to_string()
}

pub fn sanitize_directory_name(name: &str) -> String {
    name.replace(|c: char| !c.is_alphanumeric() && c != '_' && c != '-', "_")
}

#[cfg(test)]
mod tests {
    use super::*;

    // Overlaps that no command can be held in: the file as two processes saw it.

    fn at_once(json: &str) -> (tempfile::TempDir, PathBuf, [HyprlayerConfig; 2]) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, json).unwrap();
        let both = [(); 2].map(|()| HyprlayerConfig::read(&path).unwrap().0);
        (dir, path, both)
    }

    fn lock(config: &mut HyprlayerConfig, key: &str) {
        config.telemetry.mode = TelemetryMode::Identified;
        config.telemetry.api_key = Some(key.to_string());
        config.telemetry.api_key_source = KeySource::Github;
        config.telemetry.org_id = Some(format!("{key}-org"));
    }

    fn policy(path: &Path) -> (TelemetryMode, Option<String>, KeySource, Option<String>) {
        let saved = HyprlayerConfig::read(path).unwrap().0.telemetry;
        (
            saved.mode,
            saved.api_key,
            saved.api_key_source,
            saved.org_id,
        )
    }

    const ENROLLED: &str = r#"{"version": 4, "telemetry":
        {"mode": "anonymous", "installationId": "i", "deviceSalt": "s"}}"#;
    const LOCKED: &str = r#"{"version": 4, "telemetry": {"mode": "anonymous", "apiKey": "old",
        "apiKeySource": "github", "installationId": "i", "deviceSalt": "s"}}"#;

    /// What is saved when `first` and `last` were both made from `loaded`.
    fn both_saved(loaded: &str, first: &str, last: &str) -> BackendConfig {
        let wrap = |backend: &str| {
            format!(r#"{{"version": 4, "thoughts": {{"user": "u", "backend": {backend}}}}}"#)
        };
        let (_dir, path, mut both) = at_once(&wrap(loaded));
        for (config, backend) in both.iter_mut().zip([first, last]) {
            config.thoughts_mut().backend = serde_json::from_str(backend).unwrap();
            config.save(&path).unwrap();
        }
        let saved = HyprlayerConfig::read(&path).unwrap().0;
        saved.thoughts.unwrap().backend
    }

    #[test]
    fn every_backend_field_merges_on_its_own() {
        for (kind, fields) in [
            ("git", &["thoughtsRepo", "reposDir", "globalDir"][..]),
            (
                "obsidian",
                &["vaultPath", "vaultSubpath", "reposDir", "globalDir"],
            ),
            ("notion", &["parentPageId", "databaseId"]),
            ("anytype", &["spaceId", "typeId", "apiTokenEnv"]),
        ] {
            let with = |changed: &[usize]| {
                let mut backend = serde_json::json!({ "kind": kind });
                for (i, field) in fields.iter().enumerate() {
                    let value = if changed.contains(&i) { "new" } else { "old" };
                    backend[*field] = value.into();
                }
                backend.to_string()
            };
            for i in 0..fields.len() {
                let others: Vec<_> = (0..fields.len()).filter(|other| *other != i).collect();
                let all: Vec<_> = (0..fields.len()).collect();
                let saved = both_saved(&with(&[]), &with(&[i]), &with(&others));
                let wanted: BackendConfig = serde_json::from_str(&with(&all)).unwrap();
                assert_eq!(saved, wanted, "{kind} {}", fields[i]);
            }
        }
    }

    #[test]
    fn a_fallback_token_name_gives_way_to_a_chosen_one() {
        let named = |name: &str| {
            format!(r#"{{"kind": "anytype", "spaceId": "s", "apiTokenEnv": "{name}"}}"#)
        };
        let none = r#"{"kind": "anytype", "spaceId": "s"}"#;
        for (first, last) in [("MINE", "ANYTYPE_API_KEY"), ("ANYTYPE_API_KEY", "MINE")] {
            let saved = both_saved(none, &named(first), &named(last));
            let saved = saved.as_anytype().unwrap().api_token_env.clone();
            assert_eq!(saved.as_deref(), Some("MINE"));
        }
    }

    #[test]
    fn two_first_runs_share_one_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let (mut one, mut two) = (HyprlayerConfig::default(), HyprlayerConfig::default());
        for (config, salt) in [(&mut one, "one"), (&mut two, "two")] {
            config.telemetry.ensure_ids(|| salt.to_string());
            config.telemetry.mode = TelemetryMode::Anonymous;
        }
        one.last_version_check = Some(7);
        two.auto_update = true;
        let id = one.telemetry.installation_id.clone();
        one.save(&path).unwrap();
        two.save(&path).unwrap();
        let saved = HyprlayerConfig::read(&path).unwrap().0;
        assert_eq!(saved.telemetry.installation_id, id);
        assert_eq!(saved.telemetry.device_salt.as_deref(), Some("one"));
        assert_eq!(
            (saved.last_version_check, saved.auto_update),
            (Some(7), true)
        );
        // The event this command sends next must carry the saved identity.
        assert_eq!(two.telemetry.installation_id, id);
    }

    #[test]
    fn opting_out_loses_to_a_lock_saved_first() {
        let (_dir, path, [mut off, mut org]) = at_once(ENROLLED);
        lock(&mut org, "new");
        org.save(&path).unwrap();
        off.telemetry.mode = TelemetryMode::Off;
        off.save(&path).unwrap();
        let (mode, key, source, org_id) = policy(&path);
        assert_eq!(
            (mode, source),
            (TelemetryMode::Identified, KeySource::Github)
        );
        assert_eq!(
            (key.as_deref(), org_id.as_deref()),
            (Some("new"), Some("new-org"))
        );
    }

    #[test]
    fn a_released_lock_is_not_restored_by_a_mode_repair() {
        let (_dir, path, [mut repair, mut refresh]) = at_once(LOCKED);
        refresh.telemetry.api_key = None;
        refresh.telemetry.api_key_source = KeySource::Default;
        refresh.save(&path).unwrap();
        repair.telemetry.mode = TelemetryMode::Identified;
        repair.save(&path).unwrap();
        assert_eq!(
            policy(&path),
            (TelemetryMode::Anonymous, None, KeySource::Default, None)
        );
    }

    #[test]
    fn an_old_file_is_not_written_back_over_a_migrated_one() {
        let old = r#"{"version": 3, "thoughts": {"user": "u", "backend": {"kind": "git",
            "thoughtsRepo": "t", "reposDir": "r", "globalDir": "g"}}}"#;
        let (_dir, path, [mut late, _]) = at_once(old);
        let mut first = HyprlayerConfig::load(&path).unwrap();
        let demo = RepoMapping::String("demo".to_string());
        first
            .thoughts_mut()
            .repo_mappings
            .insert("/demo".to_string(), demo);
        first.save(&path).unwrap();
        late.save(&path).unwrap();
        let saved = HyprlayerConfig::read(&path).unwrap().0;
        assert_eq!(saved.version, Some(4));
        assert!(saved.thoughts.unwrap().repo_mappings.contains_key("/demo"));
    }

    #[test]
    fn a_second_save_keeps_what_the_first_one_found() {
        let (_dir, path, [mut twice, mut other]) = at_once(ENROLLED);
        other.auto_update = true;
        other
            .thoughts_mut()
            .repo_mappings
            .insert("/demo".to_string(), RepoMapping::String("demo".to_string()));
        other.save(&path).unwrap();
        for check in [1, 2] {
            twice.last_version_check = Some(check);
            twice.save(&path).unwrap();
        }
        let saved = HyprlayerConfig::read(&path).unwrap().0;
        assert_eq!(
            (saved.last_version_check, saved.auto_update),
            (Some(2), true)
        );
        assert!(saved.thoughts.unwrap().repo_mappings.contains_key("/demo"));
    }

    fn git_thoughts(thoughts_repo: &str, repos_dir: &str, global_dir: &str) -> ThoughtsConfig {
        ThoughtsConfig {
            user: "testuser".to_string(),
            backend: BackendConfig::Git(GitConfig {
                thoughts_repo: thoughts_repo.to_string(),
                repos_dir: repos_dir.to_string(),
                global_dir: global_dir.to_string(),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn thoughts_config_default_values() {
        let config = ThoughtsConfig::default();
        assert_eq!(config.user, "");
        assert_eq!(config.backend, BackendConfig::default());
        assert!(config.repo_mappings.is_empty());
        assert!(config.profiles.is_empty());
    }

    #[test]
    fn hyprlayer_config_save_load_round_trip() {
        let temp_dir = std::env::temp_dir().join("hyprlayer_test_config_round_trip");
        let config_path = temp_dir.join("config.json");

        let mut config = HyprlayerConfig {
            version: Some(4),
            last_version_check: Some(1700000000),
            last_agent_check: Some(1700000000),
            agents_installed_sha: Some("abc123def456".to_string()),
            agents_installed_version: Some("1.6.0".to_string()),
            agents_pinned_version: Some("1.5.9".to_string()),
            agents_kept: Vec::new(),
            disable_update_check: true,
            auto_update: true,
            thoughts: Some(git_thoughts("~/thoughts", "repos", "global")),
            telemetry: TelemetryConfig::default(),
            loaded: None,
        };

        config.save(&config_path).unwrap();
        let loaded = HyprlayerConfig::load(&config_path).unwrap();

        assert_eq!(loaded.version, Some(4));
        assert_eq!(loaded.last_version_check, Some(1700000000));
        assert_eq!(loaded.last_agent_check, Some(1700000000));
        assert_eq!(loaded.agents_installed_sha.as_deref(), Some("abc123def456"));
        assert_eq!(loaded.agents_installed_version.as_deref(), Some("1.6.0"));
        assert_eq!(loaded.agents_pinned_version.as_deref(), Some("1.5.9"));
        assert!(loaded.disable_update_check);
        assert!(loaded.auto_update);

        let thoughts = loaded.thoughts.unwrap();
        assert_eq!(
            thoughts.backend.as_git().unwrap().thoughts_repo,
            "~/thoughts"
        );
        assert_eq!(thoughts.user, "testuser");
        assert!(thoughts.repo_mappings.is_empty());

        fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn migrate_v1_full_config() {
        let json = r#"{
            "thoughts": {
                "thoughtsRepo": "~/thoughts",
                "reposDir": "repos",
                "globalDir": "global",
                "user": "testuser",
                "agentTool": "claude",
                "repoMappings": {},
                "profiles": {},
                "lastVersionCheck": 1700000000,
                "disableUpdateCheck": false
            }
        }"#;
        let v2 = HyprlayerConfig::migrate_v1(json).unwrap();
        let serialized = serde_json::to_string(&v2).unwrap();
        let v3 = HyprlayerConfig::migrate_v2(&serialized).unwrap();
        let config = HyprlayerConfig::migrate_v3(v3);

        assert_eq!(config.version, Some(4));
        assert_eq!(config.last_version_check, Some(1700000000));
        assert!(!config.disable_update_check);

        let thoughts = config.thoughts.as_ref().unwrap();
        let git = thoughts.backend.as_git().unwrap();
        assert_eq!(git.thoughts_repo, "~/thoughts");
        assert_eq!(thoughts.user, "testuser");

        let serialized = serde_json::to_value(config).unwrap();
        assert!(serialized.get("ai").is_none());
    }

    #[test]
    fn migrate_v1_ignores_retired_agent_selector() {
        let json = r#"{
            "thoughts": {
                "thoughtsRepo": "",
                "reposDir": "",
                "globalDir": "",
                "user": "",
                "agentTool": "retired-tool"
            }
        }"#;
        let v2 = HyprlayerConfig::migrate_v1(json).unwrap();
        let config = HyprlayerConfig::migrate_v2(&serde_json::to_string(&v2).unwrap()).unwrap();

        let thoughts = config.thoughts.unwrap();
        assert!(!thoughts.is_thoughts_configured());
    }

    #[test]
    fn migrate_v1_no_thoughts_key() {
        let json = r#"{}"#;
        let v2 = HyprlayerConfig::migrate_v1(json).unwrap();
        let v3 = HyprlayerConfig::migrate_v2(&serde_json::to_string(&v2).unwrap()).unwrap();
        let config = HyprlayerConfig::migrate_v3(v3);
        assert_eq!(config.version, Some(4));
        assert!(config.thoughts.is_none());
    }

    #[test]
    fn migrate_v1_minimal_thoughts() {
        let json = r#"{"thoughts": {"thoughtsRepo": "~/t", "reposDir": "r", "globalDir": "g", "user": "u"}}"#;
        let v2 = HyprlayerConfig::migrate_v1(json).unwrap();
        let v3 = HyprlayerConfig::migrate_v2(&serde_json::to_string(&v2).unwrap()).unwrap();
        let config = HyprlayerConfig::migrate_v3(v3);
        assert_eq!(config.version, Some(4));
        assert!(config.last_version_check.is_none());
        assert!(!config.disable_update_check);

        let thoughts = config.thoughts.unwrap();
        let git = thoughts.backend.as_git().unwrap();
        assert_eq!(git.thoughts_repo, "~/t");
        assert!(thoughts.is_thoughts_configured());
    }

    #[test]
    fn migrate_v1_then_v2_chains_correctly() {
        // v1 config: no version key, AI fields under thoughts. Should land at v4.
        let temp_dir = std::env::temp_dir().join("hyprlayer_test_v1_chain");
        let config_path = temp_dir.join("config.json");
        fs::create_dir_all(&temp_dir).unwrap();

        let v1_json = r#"{
            "thoughts": {
                "thoughtsRepo": "~/thoughts",
                "reposDir": "repos",
                "globalDir": "global",
                "user": "alice",
                "agentTool": "claude"
            }
        }"#;
        fs::write(&config_path, v1_json).unwrap();

        let cfg = HyprlayerConfig::load(&config_path).unwrap();
        assert_eq!(cfg.version, Some(4));
        let thoughts = cfg.thoughts.unwrap();
        let git = thoughts.backend.as_git().unwrap();
        assert_eq!(git.thoughts_repo, "~/thoughts");

        let on_disk: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
        assert_eq!(on_disk["version"], 4);
        assert_eq!(on_disk["thoughts"]["backend"]["kind"], "git");

        fs::remove_dir_all(&temp_dir).ok();
    }

    /// A v3 config on disk that pre-dates the agent auto-reinstall fields
    /// must load with both new fields as `None`. The load also rewrites the
    /// file as v4 since that's the current schema version.
    #[test]
    fn v3_config_without_agent_fields_loads_with_none() {
        let temp_dir = std::env::temp_dir().join("hyprlayer_test_v3_without_agent_fields");
        fs::create_dir_all(&temp_dir).unwrap();
        let config_path = temp_dir.join("config.json");

        let v3_json = r#"{
            "version": 3,
            "lastVersionCheck": 1700000000,
            "disableUpdateCheck": false,
            "thoughts": {
                "user": "alice",
                "backend": {
                    "kind": "git",
                    "thoughtsRepo": "~/t",
                    "reposDir": "repos",
                    "globalDir": "global"
                }
            }
        }"#;
        fs::write(&config_path, v3_json).unwrap();

        let cfg = HyprlayerConfig::load(&config_path).unwrap();
        assert_eq!(cfg.version, Some(4));
        assert!(cfg.last_agent_check.is_none());
        assert!(cfg.agents_installed_sha.is_none());

        fs::remove_dir_all(&temp_dir).ok();
    }

    /// The 1.6.0 migration: a config written by an older CLI records only
    /// `agentsInstalledSha`, so the assets version reads as unknown and the
    /// first run installs. The stabilisation is the part that matters — a
    /// resolution that stayed stale after recording would reinstall the
    /// bundle on every startup, forever — so the decision is run repeatedly
    /// and must fire exactly once.
    #[test]
    fn sha_only_config_migrates_to_one_install_then_stabilises() {
        let temp_dir = std::env::temp_dir().join("hyprlayer_test_assets_version_migration");
        fs::create_dir_all(&temp_dir).unwrap();
        let config_path = temp_dir.join("config.json");

        let legacy_json = r#"{
            "version": 4,
            "lastVersionCheck": 1700000000,
            "lastAgentCheck": 1700000001,
            "agentsInstalledSha": "abc123def456"
        }"#;
        fs::write(&config_path, legacy_json).unwrap();

        let mut cfg = HyprlayerConfig::load(&config_path).unwrap();
        assert!(
            cfg.agents_installed_version.is_none(),
            "the field post-dates this config, so it must default to unknown"
        );

        let mut installs = 0;
        for _ in 0..5 {
            if cfg.assets_need_refresh() {
                installs += 1;
                let version = cfg.desired_assets_version().to_string();
                cfg.record_assets_version(&version);
            }
        }

        assert_eq!(
            installs, 1,
            "the migration must install once and be a no-op thereafter"
        );
        assert_eq!(
            cfg.agents_installed_version.as_deref(),
            Some(env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(
            cfg.agents_installed_sha.as_deref(),
            Some("abc123def456"),
            "the legacy SHA is retained for the frozen-tree fallback"
        );
        assert!(
            cfg.last_agent_check.is_none(),
            "a completed refresh clears the failed-refresh backoff anchor"
        );

        // And it survives the round-trip to disk: reloading must not
        // resurrect the unknown state.
        cfg.save(&config_path).unwrap();
        let reloaded = HyprlayerConfig::load(&config_path).unwrap();
        assert!(!reloaded.assets_need_refresh());

        fs::remove_dir_all(&temp_dir).ok();
    }

    /// A pin is the whole point of the field: it must beat the binary's own
    /// version, and it must make an install-of-the-binary-version look stale.
    #[test]
    fn desired_assets_version_prefers_the_pin() {
        let mut cfg = HyprlayerConfig::default();
        assert_eq!(cfg.desired_assets_version(), env!("CARGO_PKG_VERSION"));

        cfg.record_assets_version(env!("CARGO_PKG_VERSION"));
        assert!(!cfg.assets_need_refresh());

        cfg.agents_pinned_version = Some("1.5.9-pinned".to_string());
        assert_eq!(cfg.desired_assets_version(), "1.5.9-pinned");
        assert!(
            cfg.assets_need_refresh(),
            "setting a pin makes the installed bundle stale immediately"
        );

        cfg.record_assets_version("1.5.9-pinned");
        assert!(!cfg.assets_need_refresh());

        // Clearing the pin sends it back to the binary's bundle, which is
        // once again a change that needs installing.
        cfg.agents_pinned_version = None;
        assert!(cfg.assets_need_refresh());
    }

    /// A pin outlives a binary upgrade: the recorded version tracks the pin,
    /// so a newer binary does not quietly pull its own bundle over the top.
    #[test]
    fn a_pin_survives_a_binary_upgrade() {
        let temp_dir = std::env::temp_dir().join("hyprlayer_test_assets_pin_survives");
        fs::create_dir_all(&temp_dir).unwrap();
        let config_path = temp_dir.join("config.json");

        let mut cfg = HyprlayerConfig {
            agents_pinned_version: Some("1.4.0".to_string()),
            ..Default::default()
        };
        cfg.record_assets_version("1.4.0");
        cfg.save(&config_path).unwrap();

        // A binary of any version reads the same file back and still wants
        // the pinned bundle, not its own.
        let reloaded = HyprlayerConfig::load(&config_path).unwrap();
        assert_eq!(reloaded.agents_pinned_version.as_deref(), Some("1.4.0"));
        assert_eq!(reloaded.desired_assets_version(), "1.4.0");
        assert_ne!(reloaded.desired_assets_version(), env!("CARGO_PKG_VERSION"));
        assert!(
            !reloaded.assets_need_refresh(),
            "the pinned bundle is already installed, whatever the binary version is"
        );

        fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn v4_config_does_not_trigger_migration() {
        let temp_dir = std::env::temp_dir().join("hyprlayer_test_v4_no_migrate");
        let config_path = temp_dir.join("config.json");

        let mut config = HyprlayerConfig {
            version: Some(4),
            thoughts: Some(git_thoughts("~/thoughts", "repos", "global")),
            ..Default::default()
        };

        config.save(&config_path).unwrap();
        let bytes_before = fs::read(&config_path).unwrap();
        let loaded = HyprlayerConfig::load(&config_path).unwrap();
        let bytes_after = fs::read(&config_path).unwrap();

        assert_eq!(bytes_before, bytes_after);

        assert_eq!(loaded.version, Some(4));
        let thoughts = loaded.thoughts.unwrap();
        assert_eq!(
            thoughts.backend.as_git().unwrap().thoughts_repo,
            "~/thoughts"
        );

        fs::remove_dir_all(&temp_dir).ok();
    }

    /// v3 → v4: purely additive. A v3 file on disk loads, gains the
    /// telemetry section initialized to default-off, and rewrites as v4.
    /// All other fields preserved.
    #[test]
    fn migrate_v3_to_v4_preserves_existing_fields() {
        let temp_dir = std::env::temp_dir().join("hyprlayer_test_v3_to_v4");
        fs::create_dir_all(&temp_dir).unwrap();
        let config_path = temp_dir.join("config.json");

        let v3_json = r#"{
            "version": 3,
            "lastVersionCheck": 1700000000,
            "lastAgentCheck": 1700000001,
            "agentsInstalledSha": "abc123",
            "disableUpdateCheck": false,
            "thoughts": {
                "user": "alice",
                "backend": {
                    "kind": "git",
                    "thoughtsRepo": "~/t",
                    "reposDir": "repos",
                    "globalDir": "global"
                }
            },
            "ai": {
                "agentTool": "claude"
            }
        }"#;
        fs::write(&config_path, v3_json).unwrap();

        let cfg = HyprlayerConfig::load(&config_path).unwrap();
        assert_eq!(cfg.version, Some(4));
        assert_eq!(cfg.last_version_check, Some(1700000000));
        assert_eq!(cfg.last_agent_check, Some(1700000001));
        assert_eq!(cfg.agents_installed_sha.as_deref(), Some("abc123"));
        assert_eq!(cfg.thoughts.as_ref().unwrap().user, "alice");
        assert_eq!(cfg.telemetry.mode, TelemetryMode::Off);
        assert!(cfg.telemetry.installation_id.is_none());
        assert!(cfg.telemetry.api_key.is_none());
        assert_eq!(cfg.telemetry.api_key_source, KeySource::Default);

        let on_disk: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
        assert_eq!(on_disk["version"], 4);
        assert_eq!(on_disk["telemetry"]["mode"], "off");
        assert!(
            on_disk.get("ai").is_none(),
            "retired agent selectors should be dropped during migration"
        );

        fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn telemetry_config_round_trip() {
        let cfg = TelemetryConfig {
            mode: TelemetryMode::Anonymous,
            installation_id: Some("11111111-2222-3333-4444-555555555555".to_string()),
            device_salt: Some("deadbeef".to_string()),
            api_key: Some("phc_test".to_string()),
            api_key_source: KeySource::Github,
            org_id: Some("acme".to_string()),
            last_flush: 1700000000,
            last_config_refresh: 1700000001,
            last_enrollment_check: 1700000002,
            hook_opt_out: false,
        };
        let json = serde_json::to_string(&cfg).unwrap();
        let back: TelemetryConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back.mode, TelemetryMode::Anonymous);
        assert_eq!(
            back.installation_id.as_deref(),
            Some("11111111-2222-3333-4444-555555555555")
        );
        assert_eq!(back.api_key_source, KeySource::Github);
        assert_eq!(back.last_flush, 1700000000);
        assert_eq!(back.last_enrollment_check, 1700000002);
    }

    #[test]
    fn telemetry_config_legacy_deserialize_supplies_zero() {
        let legacy = r#"{
            "mode": "off",
            "apiKeySource": "default",
            "lastFlush": 0,
            "lastConfigRefresh": 0
        }"#;
        let cfg: TelemetryConfig = serde_json::from_str(legacy).unwrap();
        assert_eq!(cfg.last_enrollment_check, 0);
    }

    #[test]
    fn telemetry_is_locked_truth_table() {
        for mode in [
            TelemetryMode::Identified,
            TelemetryMode::Anonymous,
            TelemetryMode::Off,
        ] {
            let cfg = TelemetryConfig {
                mode,
                api_key: Some("phc_org".to_string()),
                api_key_source: KeySource::Github,
                ..Default::default()
            };
            assert!(cfg.is_locked(), "expected locked for mode {mode:?}");
        }

        for source in [KeySource::Default, KeySource::Manual] {
            let cfg = TelemetryConfig {
                mode: TelemetryMode::Identified,
                api_key: Some("phc_x".to_string()),
                api_key_source: source,
                ..Default::default()
            };
            assert!(!cfg.is_locked(), "expected unlocked for source {source:?}");
        }

        let github_no_key = TelemetryConfig {
            mode: TelemetryMode::Identified,
            api_key: None,
            api_key_source: KeySource::Github,
            ..Default::default()
        };
        assert!(!github_no_key.is_locked());
    }

    #[test]
    fn telemetry_mode_serializes_lowercase() {
        assert_eq!(
            serde_json::to_string(&TelemetryMode::Off).unwrap(),
            "\"off\""
        );
        assert_eq!(
            serde_json::to_string(&TelemetryMode::Anonymous).unwrap(),
            "\"anonymous\""
        );
        assert_eq!(
            serde_json::to_string(&TelemetryMode::Identified).unwrap(),
            "\"identified\""
        );
    }

    #[test]
    fn key_source_serializes_lowercase() {
        assert_eq!(
            serde_json::to_string(&KeySource::Default).unwrap(),
            "\"default\""
        );
        assert_eq!(
            serde_json::to_string(&KeySource::Github).unwrap(),
            "\"github\""
        );
        assert_eq!(
            serde_json::to_string(&KeySource::Manual).unwrap(),
            "\"manual\""
        );
    }

    #[test]
    fn migrate_v2_git_round_trip() {
        let json = r#"{
            "version": 2,
            "thoughts": {
                "thoughtsRepo": "~/thoughts",
                "reposDir": "repos",
                "globalDir": "global",
                "user": "alice",
                "backend": "git"
            }
        }"#;
        let cfg = HyprlayerConfig::migrate_v2(json).unwrap();
        assert_eq!(cfg.version, Some(3));
        let git = cfg.thoughts.unwrap().backend.as_git().cloned().unwrap();
        assert_eq!(git.thoughts_repo, "~/thoughts");
        assert_eq!(git.repos_dir, "repos");
        assert_eq!(git.global_dir, "global");
    }

    #[test]
    fn migrate_v2_obsidian_round_trip() {
        let json = r#"{
            "version": 2,
            "thoughts": {
                "thoughtsRepo": "",
                "reposDir": "repos",
                "globalDir": "global",
                "user": "alice",
                "backend": "obsidian",
                "backendSettings": {
                    "vaultPath": "/vault",
                    "vaultSubpath": "hyprlayer"
                }
            }
        }"#;
        let cfg = HyprlayerConfig::migrate_v2(json).unwrap();
        let o = cfg
            .thoughts
            .unwrap()
            .backend
            .as_obsidian()
            .cloned()
            .unwrap();
        assert_eq!(o.vault_path, "/vault");
        assert_eq!(o.vault_subpath.as_deref(), Some("hyprlayer"));
        assert_eq!(o.repos_dir, "repos");
        assert_eq!(o.global_dir, "global");
    }

    #[test]
    fn migrate_v2_notion_round_trip() {
        let json = r#"{
            "version": 2,
            "thoughts": {
                "thoughtsRepo": "",
                "reposDir": "repos",
                "globalDir": "global",
                "user": "alice",
                "backend": "notion",
                "backendSettings": {
                    "parentPageId": "p1",
                    "databaseId": "d1"
                }
            }
        }"#;
        let cfg = HyprlayerConfig::migrate_v2(json).unwrap();
        let n = cfg.thoughts.unwrap().backend.as_notion().cloned().unwrap();
        assert_eq!(n.parent_page_id, "p1");
        assert_eq!(n.database_id.as_deref(), Some("d1"));
    }

    #[test]
    fn migrate_v2_anytype_round_trip() {
        let json = r#"{
            "version": 2,
            "thoughts": {
                "thoughtsRepo": "",
                "reposDir": "repos",
                "globalDir": "global",
                "user": "alice",
                "backend": "anytype",
                "backendSettings": {
                    "spaceId": "s1",
                    "typeId": "t1",
                    "apiTokenEnv": "ANYTYPE_API_KEY"
                }
            }
        }"#;
        let cfg = HyprlayerConfig::migrate_v2(json).unwrap();
        let a = cfg.thoughts.unwrap().backend.as_anytype().cloned().unwrap();
        assert_eq!(a.space_id, "s1");
        assert_eq!(a.type_id.as_deref(), Some("t1"));
        assert_eq!(a.api_token_env.as_deref(), Some("ANYTYPE_API_KEY"));
    }

    #[test]
    fn migrate_v2_strips_unused_filesystem_fields_from_notion() {
        // Reproducer: the v2 init path always wrote `reposDir: "repos"` and
        // `globalDir: "global"` even for Notion. After v3, those are NOT part
        // of NotionConfig, so the on-disk shape should not contain them.
        let json = r#"{
            "version": 2,
            "thoughts": {
                "thoughtsRepo": "/will/be/discarded",
                "reposDir": "repos",
                "globalDir": "global",
                "user": "alice",
                "backend": "notion",
                "backendSettings": {
                    "parentPageId": "p1"
                }
            }
        }"#;
        let cfg = HyprlayerConfig::migrate_v2(json).unwrap();
        let serialized = serde_json::to_value(&cfg).unwrap();
        let backend = &serialized["thoughts"]["backend"];
        assert_eq!(backend["kind"], "notion");
        assert!(backend.get("thoughtsRepo").is_none());
        assert!(backend.get("reposDir").is_none());
        assert!(backend.get("globalDir").is_none());
        assert!(serialized["thoughts"].get("thoughtsRepo").is_none());
        assert!(serialized["thoughts"].get("reposDir").is_none());
        assert!(serialized["thoughts"].get("globalDir").is_none());
        assert!(serialized["thoughts"].get("backendSettings").is_none());
    }

    #[test]
    fn migrate_v2_notion_drops_stale_anytype_token() {
        // v2 had a single shared BackendSettings union, so a stale `apiTokenEnv`
        // could be left over from a prior anytype init. The v3 NotionConfig
        // has no such field at all — migration should drop it.
        let json = r#"{
            "version": 2,
            "thoughts": {
                "thoughtsRepo": "",
                "reposDir": "repos",
                "globalDir": "global",
                "user": "alice",
                "backend": "notion",
                "backendSettings": {
                    "parentPageId": "p1",
                    "apiTokenEnv": "STALE_ANYTYPE_KEY",
                    "spaceId": "stale-space"
                }
            }
        }"#;
        let cfg = HyprlayerConfig::migrate_v2(json).unwrap();
        let serialized = serde_json::to_value(&cfg).unwrap();
        let backend = &serialized["thoughts"]["backend"];
        assert_eq!(backend["kind"], "notion");
        assert!(backend.get("apiTokenEnv").is_none());
        assert!(backend.get("spaceId").is_none());
    }

    #[test]
    fn migrate_v2_preserves_profiles_with_mixed_backends() {
        let json = r#"{
            "version": 2,
            "thoughts": {
                "thoughtsRepo": "~/t",
                "reposDir": "repos",
                "globalDir": "global",
                "user": "alice",
                "backend": "git",
                "profiles": {
                    "obs": {
                        "thoughtsRepo": "",
                        "reposDir": "repos",
                        "globalDir": "global",
                        "backend": "obsidian",
                        "backendSettings": {
                            "vaultPath": "/vault"
                        }
                    },
                    "anyt": {
                        "thoughtsRepo": "",
                        "reposDir": "repos",
                        "globalDir": "global",
                        "backend": "anytype",
                        "backendSettings": {
                            "spaceId": "s1"
                        }
                    }
                }
            }
        }"#;
        let cfg = HyprlayerConfig::migrate_v2(json).unwrap();
        let thoughts = cfg.thoughts.unwrap();
        assert!(matches!(thoughts.backend, BackendConfig::Git(_)));
        let obs = thoughts.profiles.get("obs").unwrap();
        assert!(matches!(obs.backend, BackendConfig::Obsidian(_)));
        let any = thoughts.profiles.get("anyt").unwrap();
        assert!(matches!(any.backend, BackendConfig::Anytype(_)));
    }

    /// A v2 Notion config on disk migrates and is rewritten in the tagged-backend
    /// shape (`version: 4`, `backend: { kind: "notion", ... }`) with no
    /// leftover top-level filesystem fields.
    #[test]
    fn migrate_v2_notion_writes_v4_shape_to_disk() {
        let temp_dir = std::env::temp_dir().join("hyprlayer_test_v2_notion_disk");
        let config_path = temp_dir.join("config.json");
        fs::create_dir_all(&temp_dir).unwrap();

        let v2_json = r#"{
            "version": 2,
            "thoughts": {
                "thoughtsRepo": "/should/not/appear",
                "reposDir": "repos",
                "globalDir": "global",
                "user": "alice",
                "backend": "notion",
                "backendSettings": {
                    "parentPageId": "p1",
                    "databaseId": "d1"
                }
            }
        }"#;
        fs::write(&config_path, v2_json).unwrap();

        let cfg = HyprlayerConfig::load(&config_path).unwrap();
        assert_eq!(cfg.version, Some(4));
        assert!(matches!(
            cfg.thoughts.as_ref().unwrap().backend,
            BackendConfig::Notion(_)
        ));

        let on_disk: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
        assert_eq!(on_disk["version"], 4);
        assert_eq!(on_disk["thoughts"]["backend"]["kind"], "notion");
        assert_eq!(on_disk["thoughts"]["backend"]["parentPageId"], "p1");
        assert_eq!(on_disk["thoughts"]["backend"]["databaseId"], "d1");
        assert!(on_disk["thoughts"].get("backendSettings").is_none());
        assert!(on_disk["thoughts"].get("thoughtsRepo").is_none());
        assert!(on_disk["thoughts"].get("reposDir").is_none());
        assert!(on_disk["thoughts"].get("globalDir").is_none());

        // Idempotency: a second load of the now-v4 file does not rewrite it.
        let bytes_after_first = fs::read(&config_path).unwrap();
        HyprlayerConfig::load(&config_path).unwrap();
        let bytes_after_second = fs::read(&config_path).unwrap();
        assert_eq!(bytes_after_first, bytes_after_second);

        fs::remove_dir_all(&temp_dir).ok();
    }

    /// A v2 Obsidian config migrates and is rewritten in the tagged-backend shape.
    #[test]
    fn migrate_v2_obsidian_writes_v4_shape_to_disk() {
        let temp_dir = std::env::temp_dir().join("hyprlayer_test_v2_obsidian_disk");
        let config_path = temp_dir.join("config.json");
        fs::create_dir_all(&temp_dir).unwrap();

        let v2_json = r#"{
            "version": 2,
            "thoughts": {
                "thoughtsRepo": "",
                "reposDir": "repos",
                "globalDir": "global",
                "user": "alice",
                "backend": "obsidian",
                "backendSettings": {
                    "vaultPath": "/vault",
                    "vaultSubpath": "hyprlayer"
                }
            }
        }"#;
        fs::write(&config_path, v2_json).unwrap();

        HyprlayerConfig::load(&config_path).unwrap();

        let on_disk: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
        assert_eq!(on_disk["version"], 4);
        assert_eq!(on_disk["thoughts"]["backend"]["kind"], "obsidian");
        assert_eq!(on_disk["thoughts"]["backend"]["vaultPath"], "/vault");
        assert_eq!(on_disk["thoughts"]["backend"]["vaultSubpath"], "hyprlayer");
        assert_eq!(on_disk["thoughts"]["backend"]["reposDir"], "repos");
        assert_eq!(on_disk["thoughts"]["backend"]["globalDir"], "global");
        assert!(on_disk["thoughts"].get("backendSettings").is_none());

        fs::remove_dir_all(&temp_dir).ok();
    }

    /// A v2 Anytype config migrates and is rewritten in the tagged-backend shape.
    #[test]
    fn migrate_v2_anytype_writes_v4_shape_to_disk() {
        let temp_dir = std::env::temp_dir().join("hyprlayer_test_v2_anytype_disk");
        let config_path = temp_dir.join("config.json");
        fs::create_dir_all(&temp_dir).unwrap();

        let v2_json = r#"{
            "version": 2,
            "thoughts": {
                "thoughtsRepo": "",
                "reposDir": "repos",
                "globalDir": "global",
                "user": "alice",
                "backend": "anytype",
                "backendSettings": {
                    "spaceId": "s1",
                    "typeId": "t1",
                    "apiTokenEnv": "ANYTYPE_API_KEY"
                }
            }
        }"#;
        fs::write(&config_path, v2_json).unwrap();

        HyprlayerConfig::load(&config_path).unwrap();

        let on_disk: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
        assert_eq!(on_disk["version"], 4);
        assert_eq!(on_disk["thoughts"]["backend"]["kind"], "anytype");
        assert_eq!(on_disk["thoughts"]["backend"]["spaceId"], "s1");
        assert_eq!(on_disk["thoughts"]["backend"]["typeId"], "t1");
        assert_eq!(
            on_disk["thoughts"]["backend"]["apiTokenEnv"],
            "ANYTYPE_API_KEY"
        );
        assert!(on_disk["thoughts"].get("backendSettings").is_none());
        assert!(on_disk["thoughts"].get("reposDir").is_none());

        fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn backend_config_serde_round_trip() {
        for cfg in [
            BackendConfig::Git(GitConfig {
                thoughts_repo: "~/t".to_string(),
                repos_dir: "r".to_string(),
                global_dir: "g".to_string(),
            }),
            BackendConfig::Obsidian(ObsidianConfig {
                vault_path: "/v".to_string(),
                vault_subpath: Some("hyprlayer".to_string()),
                repos_dir: "r".to_string(),
                global_dir: "g".to_string(),
            }),
            BackendConfig::Notion(NotionConfig {
                parent_page_id: "p".to_string(),
                database_id: Some("d".to_string()),
            }),
            BackendConfig::Anytype(AnytypeConfig {
                space_id: "s".to_string(),
                type_id: Some("t".to_string()),
                api_token_env: Some("ANYTYPE_API_KEY".to_string()),
            }),
        ] {
            let json = serde_json::to_string(&cfg).unwrap();
            let back: BackendConfig = serde_json::from_str(&json).unwrap();
            assert_eq!(back, cfg);
        }
    }

    #[test]
    fn backend_config_kind_returns_matching_discriminant() {
        assert_eq!(
            BackendConfig::Git(GitConfig::default()).kind(),
            BackendKind::Git
        );
        assert_eq!(
            BackendConfig::Obsidian(ObsidianConfig::default()).kind(),
            BackendKind::Obsidian
        );
        assert_eq!(
            BackendConfig::Notion(NotionConfig::default()).kind(),
            BackendKind::Notion
        );
        assert_eq!(
            BackendConfig::Anytype(AnytypeConfig::default()).kind(),
            BackendKind::Anytype
        );
    }

    #[test]
    fn backend_config_default_is_git() {
        assert_eq!(BackendConfig::default().kind(), BackendKind::Git);
    }

    #[test]
    fn sanitize_directory_name_replaces_special_chars() {
        assert_eq!(sanitize_directory_name("my-project"), "my-project");
        assert_eq!(sanitize_directory_name("my_project"), "my_project");
        assert_eq!(sanitize_directory_name("my project"), "my_project");
        assert_eq!(sanitize_directory_name("my/project"), "my_project");
        assert_eq!(sanitize_directory_name("my.project.rs"), "my_project_rs");
    }

    #[test]
    fn get_repo_name_from_path_extracts_last_component() {
        assert_eq!(
            get_repo_name_from_path(Path::new("/home/user/projects/myrepo")),
            "myrepo"
        );
        assert_eq!(get_repo_name_from_path(Path::new("/")), "unnamed_repo");
    }

    #[test]
    fn repo_mapping_string_variant() {
        let mapping = RepoMapping::new("my-repo", &None);
        assert_eq!(mapping.repo(), "my-repo");
        assert!(mapping.profile().is_none());
    }

    #[test]
    fn repo_mapping_object_variant_with_profile() {
        let mapping = RepoMapping::new("my-repo", &Some("work".to_string()));
        assert_eq!(mapping.repo(), "my-repo");
        assert_eq!(mapping.profile(), Some("work"));
    }

    #[test]
    fn is_thoughts_configured_returns_false_for_default() {
        let config = ThoughtsConfig::default();
        assert!(!config.is_thoughts_configured());
    }

    #[test]
    fn is_thoughts_configured_per_variant() {
        // Git: requires all three filesystem fields plus user.
        let mut t = git_thoughts("~/t", "r", "g");
        assert!(t.is_thoughts_configured());
        t.user = String::new();
        assert!(!t.is_thoughts_configured());

        let t = ThoughtsConfig {
            user: "u".to_string(),
            backend: BackendConfig::Git(GitConfig {
                thoughts_repo: "~/t".to_string(),
                repos_dir: String::new(),
                global_dir: "g".to_string(),
            }),
            ..Default::default()
        };
        assert!(!t.is_thoughts_configured());

        // Obsidian: requires vault_path + repos_dir + global_dir + user.
        let t = ThoughtsConfig {
            user: "u".to_string(),
            backend: BackendConfig::Obsidian(ObsidianConfig {
                vault_path: "/v".to_string(),
                vault_subpath: None,
                repos_dir: "r".to_string(),
                global_dir: "g".to_string(),
            }),
            ..Default::default()
        };
        assert!(t.is_thoughts_configured());

        let t = ThoughtsConfig {
            user: "u".to_string(),
            backend: BackendConfig::Obsidian(ObsidianConfig {
                vault_path: String::new(),
                vault_subpath: None,
                repos_dir: "r".to_string(),
                global_dir: "g".to_string(),
            }),
            ..Default::default()
        };
        assert!(!t.is_thoughts_configured());

        // Notion: requires parent_page_id + user.
        let t = ThoughtsConfig {
            user: "u".to_string(),
            backend: BackendConfig::Notion(NotionConfig {
                parent_page_id: "p".to_string(),
                database_id: None,
            }),
            ..Default::default()
        };
        assert!(t.is_thoughts_configured());

        let t = ThoughtsConfig {
            user: "u".to_string(),
            backend: BackendConfig::Notion(NotionConfig::default()),
            ..Default::default()
        };
        assert!(!t.is_thoughts_configured());

        // Anytype: requires space_id + user.
        let t = ThoughtsConfig {
            user: "u".to_string(),
            backend: BackendConfig::Anytype(AnytypeConfig {
                space_id: "s".to_string(),
                type_id: None,
                api_token_env: None,
            }),
            ..Default::default()
        };
        assert!(t.is_thoughts_configured());

        let t = ThoughtsConfig {
            user: "u".to_string(),
            backend: BackendConfig::Anytype(AnytypeConfig::default()),
            ..Default::default()
        };
        assert!(!t.is_thoughts_configured());
    }

    #[test]
    fn backend_kind_default_is_git() {
        assert_eq!(BackendKind::default(), BackendKind::Git);
    }

    #[test]
    fn backend_kind_serde_round_trip() {
        for kind in [
            BackendKind::Git,
            BackendKind::Obsidian,
            BackendKind::Notion,
            BackendKind::Anytype,
        ] {
            let json = serde_json::to_string(&kind).unwrap();
            let back: BackendKind = serde_json::from_str(&json).unwrap();
            assert_eq!(back, kind);
        }
    }

    #[test]
    fn backend_kind_serializes_lowercase() {
        assert_eq!(serde_json::to_string(&BackendKind::Git).unwrap(), "\"git\"");
        assert_eq!(
            serde_json::to_string(&BackendKind::Obsidian).unwrap(),
            "\"obsidian\""
        );
        assert_eq!(
            serde_json::to_string(&BackendKind::Notion).unwrap(),
            "\"notion\""
        );
        assert_eq!(
            serde_json::to_string(&BackendKind::Anytype).unwrap(),
            "\"anytype\""
        );
    }

    #[test]
    fn obsidian_root_joins_vault_and_subpath() {
        let s = ObsidianConfig {
            vault_path: "/vault".to_string(),
            vault_subpath: Some("hyprlayer".to_string()),
            repos_dir: "r".to_string(),
            global_dir: "g".to_string(),
        };
        assert_eq!(
            s.obsidian_root().unwrap(),
            PathBuf::from("/vault/hyprlayer")
        );
    }

    #[test]
    fn obsidian_root_handles_empty_subpath() {
        let s = ObsidianConfig {
            vault_path: "/vault".to_string(),
            vault_subpath: Some(String::new()),
            repos_dir: "r".to_string(),
            global_dir: "g".to_string(),
        };
        assert_eq!(s.obsidian_root().unwrap(), PathBuf::from("/vault"));
    }

    #[test]
    fn obsidian_root_handles_missing_subpath() {
        let s = ObsidianConfig {
            vault_path: "/vault".to_string(),
            vault_subpath: None,
            repos_dir: "r".to_string(),
            global_dir: "g".to_string(),
        };
        assert_eq!(s.obsidian_root().unwrap(), PathBuf::from("/vault"));
    }

    #[test]
    fn obsidian_root_expands_tilde() {
        let s = ObsidianConfig {
            vault_path: "~/vault".to_string(),
            vault_subpath: Some("hyprlayer".to_string()),
            repos_dir: "r".to_string(),
            global_dir: "g".to_string(),
        };
        let root = s.obsidian_root().unwrap();
        let home = crate::paths::home_dir().unwrap();
        assert_eq!(root, home.join("vault").join("hyprlayer"));
    }

    #[test]
    fn obsidian_root_returns_none_without_vault_path() {
        let s = ObsidianConfig::default();
        assert!(s.obsidian_root().is_none());
    }

    #[test]
    fn effective_config_resolves_backend_from_profile() {
        let mut cfg = ThoughtsConfig {
            user: "u".to_string(),
            backend: BackendConfig::Git(GitConfig {
                thoughts_repo: "~/t".to_string(),
                repos_dir: "repos".to_string(),
                global_dir: "global".to_string(),
            }),
            ..Default::default()
        };
        cfg.profiles.insert(
            "obs".to_string(),
            ProfileConfig {
                backend: BackendConfig::Obsidian(ObsidianConfig {
                    vault_path: "/vault".to_string(),
                    vault_subpath: None,
                    repos_dir: "repos".to_string(),
                    global_dir: "global".to_string(),
                }),
            },
        );
        cfg.repo_mappings.insert(
            "/some/repo".to_string(),
            RepoMapping::new("myproj", &Some("obs".to_string())),
        );

        let eff = cfg.effective_config_for("/some/repo");
        let obs = eff.backend.as_obsidian().unwrap();
        assert_eq!(obs.vault_path, "/vault");
        assert_eq!(eff.profile_name.as_deref(), Some("obs"));
    }

    #[test]
    fn effective_config_falls_back_to_top_level_backend() {
        let cfg = ThoughtsConfig {
            user: "u".to_string(),
            backend: BackendConfig::Obsidian(ObsidianConfig {
                vault_path: "/vault".to_string(),
                vault_subpath: None,
                repos_dir: "repos".to_string(),
                global_dir: "global".to_string(),
            }),
            ..Default::default()
        };
        let eff = cfg.effective_config_for("/unmapped/repo");
        assert_eq!(eff.backend.kind(), BackendKind::Obsidian);
        assert_eq!(eff.backend.as_obsidian().unwrap().vault_path, "/vault");
        assert!(eff.mapped_name.is_none());
    }
}
