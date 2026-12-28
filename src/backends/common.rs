use anyhow::{Context, Result};
use colored::Colorize;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::notes_guard::{self, Junctions};
use super::search_copies;
use crate::commands::telemetry::hook::shell_quote;
use crate::config::BackendConfig;

/// Build the `KEY=VALUE` pair to pass as `<cli> mcp add -e <pair>`.
///
/// `Command::new` does not invoke a shell, and `claude mcp add -e` stores its
/// argument verbatim in `~/.claude.json`. So `"NOTION_TOKEN=$NOTION_TOKEN"`
/// would land there as a literal placeholder and the MCP server would send
/// that string as the bearer token — every request 401s. Resolve the value
/// ourselves and pass it through expanded.
pub fn resolve_mcp_env_pair(env_var: &str) -> Result<String> {
    let value = std::env::var(env_var).map_err(|_| {
        anyhow::anyhow!(
            "Env var {} is not set. Export it before running init so the token \
             can be stored in the MCP registration.",
            env_var
        )
    })?;
    Ok(format!("{}={}", env_var, value))
}

/// Warn (don't auto-remove) when a `<code_repo>/thoughts/` directory or
/// symlink is left over from a prior filesystem backend. Used by Notion and
/// Anytype, which store content externally and have no use for the path.
/// Uses `symlink_metadata` so broken symlinks — the most likely shape after
/// the user deletes the old thoughts repo — still trip the warning.
pub fn warn_stale_thoughts_dir(code_repo: &Path, content_location: &str) {
    let stale = code_repo.join("thoughts");
    if stale.symlink_metadata().is_err() {
        return;
    }
    let remove = if cfg!(windows) {
        "If you don't need the old links, delete that folder.".to_string()
    } else {
        // No slash at the end: `rm` would empty the folder behind a link.
        let path = shell_quote(&stale.display().to_string());
        format!("If you don't need the old links, remove it:\n    rm -rf {path}")
    };
    eprintln!(
        "{}",
        format!(
            "Warning: stale `thoughts/` directory at {}.\n{content_location}.\n\n{remove}",
            stale.display()
        )
        .yellow()
    );
}

/// The filesystem-only fields used by the Git and Obsidian backends to lay
/// out the on-disk thoughts tree. Notion and Anytype have no analogue.
pub struct FilesystemDirs<'a> {
    pub repos_dir: &'a str,
    pub global_dir: &'a str,
    pub user: &'a str,
    pub mapped_name: &'a str,
}

/// Where a filesystem backend keeps the notes.
pub struct NotesRoot {
    pub path: PathBuf,
    pub repos_dir: String,
    pub global_dir: String,
    /// Read from the config, not guessed from links, so everything in `path` is notes.
    pub configured: bool,
}

impl NotesRoot {
    pub fn folders(&self) -> Vec<PathBuf> {
        let named = [&self.repos_dir, &self.global_dir].map(|dir| self.path.join(dir));
        let whole = self.configured.then(|| self.path.clone());
        whole.into_iter().chain(named).collect()
    }

    /// Where `init` last pointed the links, if `shared` and `global` agree on one root.
    fn of_links(thoughts_dir: &Path) -> Option<Self> {
        let shared = stored_target(&thoughts_dir.join("shared"))?;
        let global = stored_target(&thoughts_dir.join("global"))?;
        let repos = shared.ancestors().nth(2)?;
        let path = repos.parent()?;
        if shared.file_name() != Some(OsStr::new("shared")) || !same_path(path, global.parent()?) {
            return None;
        }
        Some(Self {
            path: path.to_path_buf(),
            repos_dir: repos.file_name()?.to_str()?.to_string(),
            global_dir: global.file_name()?.to_str()?.to_string(),
            configured: false,
        })
    }

    pub fn of(backend: &BackendConfig) -> Option<Self> {
        Some(Self {
            path: backend.filesystem_content_root()?,
            repos_dir: backend.filesystem_repos_dir()?.to_string(),
            global_dir: backend.filesystem_global_dir()?.to_string(),
            configured: true,
        })
    }
}

/// Create the `repos/<mapped>/<user>`, `repos/<mapped>/shared`,
/// `global/<user>`, `global/shared` tree rooted at `root`.
pub fn setup_directory_structure_at(root: &Path, dirs: &FilesystemDirs) -> Result<()> {
    let repo_thoughts_path = root.join(dirs.repos_dir).join(dirs.mapped_name);
    fs::create_dir_all(repo_thoughts_path.join(dirs.user))?;
    fs::create_dir_all(repo_thoughts_path.join("shared"))?;

    let global_path = root.join(dirs.global_dir);
    fs::create_dir_all(global_path.join(dirs.user))?;
    fs::create_dir_all(global_path.join("shared"))?;

    Ok(())
}

/// What `<code_repo>/thoughts` holds, judged without following any link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThoughtsDir {
    Absent,
    /// Nothing but links and `searchable/`, so init may finish it.
    Ours {
        has_links: bool,
    },
    /// Something init didn't make and must not touch.
    Foreign,
}

pub fn inspect_thoughts_dir(thoughts_dir: &Path) -> Result<ThoughtsDir> {
    let metadata = match fs::symlink_metadata(thoughts_dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(ThoughtsDir::Absent),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Failed to inspect {}", thoughts_dir.display()));
        }
    };
    if !metadata.is_dir() {
        return Ok(ThoughtsDir::Foreign);
    }

    let mut has_links = false;
    for entry in fs::read_dir(thoughts_dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let name = entry.file_name();
        if kind.is_file() && is_system_file(&name) {
            continue;
        }
        if kind.is_symlink() {
            has_links = true;
        } else if !(kind.is_dir()
            && (name == "searchable"
                || is_half_made_link(&entry.path())
                || (name == ".git" && notes_guard::is_guard(thoughts_dir))))
        {
            return Ok(ThoughtsDir::Foreign);
        }
    }
    Ok(ThoughtsDir::Ours { has_links })
}

/// Finder and Explorer add these by themselves, so they don't make the folder the person's own.
pub fn is_system_file(name: &OsStr) -> bool {
    name == ".DS_Store"
        || name.eq_ignore_ascii_case("Thumbs.db")
        || name.eq_ignore_ascii_case("desktop.ini")
}

const NEW_LINK: &str = ".hyprlayer-new-";
const OLD_LINK: &str = ".hyprlayer-old-";

/// A junction is a folder first, so a crash can leave an empty one under its temporary name.
fn is_half_made_link(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(NEW_LINK))
        // `read_dir` would follow a finished link, which can't be removed as a folder.
        && fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
        && fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none())
}

/// Each `(link, target)` pair that makes up a set-up `thoughts/`.
fn thoughts_links(root: &Path, code_repo: &Path, dirs: &FilesystemDirs) -> [(PathBuf, PathBuf); 3] {
    let thoughts_dir = code_repo.join("thoughts");
    let project = root.join(dirs.repos_dir).join(dirs.mapped_name);
    // `shared` goes last: until it moves, a retry can still tell which project came before.
    [
        (thoughts_dir.join(dirs.user), project.join(dirs.user)),
        (thoughts_dir.join("global"), root.join(dirs.global_dir)),
        (thoughts_dir.join("shared"), project.join("shared")),
    ]
}

/// Read, not followed: some Windows processes can't cross a healthy junction (error 448).
pub fn stored_target(link: &Path) -> Option<PathBuf> {
    let target = fs::read_link(link).ok()?;
    Some(match link.parent() {
        Some(parent) => parent.join(target),
        None => target,
    })
}

/// Without the `\\?\` prefix a junction's stored target can carry.
pub fn plain_path(path: &Path) -> PathBuf {
    let plain = path.to_str().and_then(|path| {
        path.strip_prefix(r"\\?\UNC\")
            .map(|share| format!(r"\\{share}"))
            .or_else(|| path.strip_prefix(r"\\?\").map(str::to_string))
    });
    let path = plain.map_or_else(|| path.to_path_buf(), PathBuf::from);
    std::path::absolute(&path).unwrap_or(path)
}

pub fn same_path(a: &Path, b: &Path) -> bool {
    plain_path(a) == plain_path(b)
        || matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
}

fn link_points_to(link: &Path, target: &Path) -> bool {
    stored_target(link).is_some_and(|stored| stored.exists() && same_path(&stored, target))
}

pub fn thoughts_links_are_current(root: &Path, code_repo: &Path, dirs: &FilesystemDirs) -> bool {
    thoughts_links(root, code_repo, dirs)
        .iter()
        .all(|(link, target)| link_points_to(link, target))
}

/// Links `thoughts/` into `root`, replacing only links that are missing or wrong.
pub fn setup_symlinks_into(root: &Path, code_repo: &Path, dirs: &FilesystemDirs) -> Result<()> {
    let thoughts_dir = code_repo.join("thoughts");
    match inspect_thoughts_dir(&thoughts_dir)? {
        ThoughtsDir::Absent => {
            fs::create_dir(&thoughts_dir)?;
            link_thoughts_into(root, code_repo, dirs).inspect_err(|_| {
                // Stays if it holds a link, which the next run can finish.
                let _ = fs::remove_dir(&thoughts_dir);
            })
        }
        ThoughtsDir::Ours { .. } => link_thoughts_into(root, code_repo, dirs),
        ThoughtsDir::Foreign => Err(foreign_thoughts_error(&thoughts_dir)),
    }
}

fn link_thoughts_into(root: &Path, code_repo: &Path, dirs: &FilesystemDirs) -> Result<()> {
    let thoughts_dir = code_repo.join("thoughts");
    if same_path(root, &thoughts_dir) {
        return Err(foreign_thoughts_error(&thoughts_dir));
    }

    let mut protected = false;
    let mut protect = || {
        if !protected {
            notes_guard::protect(code_repo, Some(root), Junctions::New)?;
            protected = true;
        }
        Ok(())
    };
    let links = thoughts_links(root, code_repo, dirs);
    let obsolete = obsolete_links(&thoughts_dir, root, dirs, &links)?;
    let moved = links.iter().any(|(link, target)| {
        stored_target(link).is_some_and(|previous| !same_path(&previous, target))
    }) || !obsolete.is_empty();
    // Read before the links move, since the copies came from where they lead now.
    let sources = search_copies::Sources::of(&thoughts_dir, &[]);
    let previous_root = NotesRoot::of_links(&thoughts_dir);

    for (link, target) in &links {
        if !link_points_to(link, target) {
            replace_link(target, link, &mut |target, new| {
                create_link(target, new, &mut protect)
            })?;
        }
    }
    for link in &obsolete {
        remove_link_if_present(link)?;
    }
    if moved {
        let notes_root = NotesRoot {
            path: root.to_path_buf(),
            repos_dir: dirs.repos_dir.to_string(),
            global_dir: dirs.global_dir.to_string(),
            configured: true,
        };
        let roots: Vec<_> = [notes_root].into_iter().chain(previous_root).collect();
        let mut kept = search_copies::clear(&thoughts_dir.join("searchable"), &sources, &roots);
        kept.retain(|file| {
            file.file_name()
                .is_some_and(|name| name != ".ignore" && !is_system_file(name))
        });
        if !kept.is_empty() {
            println!(
                "{}\n{}",
                "Search may show old notes, because Hyprlayer can't tell whether it made these:"
                    .yellow(),
                list_paths(&kept, code_repo)
            );
        }
    }
    Ok(())
}

/// One line for each path, as seen from the code repository.
pub fn list_paths(paths: &[PathBuf], code_repo: &Path) -> String {
    let lines: Vec<_> = paths
        .iter()
        .map(|path| {
            format!(
                "  {}",
                path.strip_prefix(code_repo).unwrap_or(path).display()
            )
        })
        .collect();
    lines.join("\n")
}

/// Links an earlier init made for a user or project that is no longer wanted.
fn obsolete_links(
    thoughts_dir: &Path,
    root: &Path,
    dirs: &FilesystemDirs,
    wanted: &[(PathBuf, PathBuf)],
) -> Result<Vec<PathBuf>> {
    let repos_path = root.join(dirs.repos_dir);
    let project = repos_path.join(dirs.mapped_name);
    let previous_project = stored_target(&thoughts_dir.join("shared"))
        .filter(|target| target.file_name() == Some(OsStr::new("shared")))
        .and_then(|target| target.parent().map(Path::to_path_buf));
    let same_user = fs::symlink_metadata(thoughts_dir.join(dirs.user)).is_ok();

    let mut obsolete = Vec::new();
    for entry in fs::read_dir(thoughts_dir)? {
        let link = entry?.path();
        let Some(target) = stored_target(&link) else {
            continue;
        };
        // Comparing targets too keeps `Sam` when `sam` is the same link on a caseless disk.
        if wanted
            .iter()
            .any(|(name, wanted)| *name == link || same_path(&target, wanted))
        {
            continue;
        }
        // Init only ever links `<name>` to `<project>/<name>`.
        let Some(parent) = target
            .parent()
            .filter(|_| target.file_name() == link.file_name())
        else {
            continue;
        };
        // With the user unchanged, another name in this project is a link someone added.
        if same_user && same_path(parent, &project) {
            continue;
        }
        let from_previous = previous_project
            .as_deref()
            .is_some_and(|previous| same_path(parent, previous));
        let from_repos = parent
            .parent()
            .is_some_and(|repos| same_path(repos, &repos_path));
        if from_previous || from_repos {
            obsolete.push(link);
        }
    }
    Ok(obsolete)
}

/// Makes the new link before moving the old one, so a failure keeps what worked.
fn replace_link(
    target: &Path,
    link: &Path,
    make: &mut dyn FnMut(&Path, &Path) -> Result<()>,
) -> Result<()> {
    let sibling = |prefix: &str| {
        let mut name = OsString::from(prefix);
        name.push(link.file_name().unwrap_or_default());
        link.with_file_name(name)
    };
    let (new, old) = (sibling(NEW_LINK), sibling(OLD_LINK));
    if is_half_made_link(&new) {
        fs::remove_dir(&new)?;
    }
    remove_link_if_present(&new)?;
    // A crash mid-swap leaves only the old link, so put it back before retrying.
    if fs::symlink_metadata(link).is_err() && fs::symlink_metadata(&old).is_ok() {
        fs::rename(&old, link)?;
    }
    remove_link_if_present(&old)?;

    if let Err(error) = make(target, &new) {
        let _ = remove_link_if_present(&new);
        return Err(error)
            .with_context(|| format!("Failed to link {} to {}", link.display(), target.display()));
    }

    let replacing = match fs::symlink_metadata(link) {
        Ok(metadata) if metadata.is_symlink() => true,
        Ok(_) => anyhow::bail!("Refusing to replace {}: it isn't a link", link.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    let swapped = (|| {
        if replacing {
            fs::rename(link, &old)?;
        }
        fs::rename(&new, link).inspect_err(|_| {
            if replacing {
                let _ = fs::rename(&old, link);
            }
        })
    })();
    if let Err(error) = swapped {
        let _ = remove_link_if_present(&new);
        return Err(error).with_context(|| format!("Failed to replace {}", link.display()));
    }
    remove_link_if_present(&old)
}

pub fn foreign_thoughts_error(thoughts_dir: &Path) -> anyhow::Error {
    anyhow::anyhow!(
        "{} holds files or folders hyprlayer didn't make. Move them elsewhere and run init again.",
        thoughts_dir.display()
    )
}

/// Removes the link itself, never what it points to.
pub fn remove_link_if_present(link: &Path) -> Result<()> {
    let metadata = match fs::symlink_metadata(link) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| format!("Failed to inspect {}", link.display()));
        }
    };
    if !metadata.is_symlink() {
        anyhow::bail!("Refusing to replace {}: it isn't a link", link.display());
    }

    #[cfg(windows)]
    let removed = {
        use std::os::windows::fs::FileTypeExt;
        // Directory links and junctions only come off with `remove_dir`.
        if metadata.file_type().is_symlink_dir() {
            fs::remove_dir(link)
        } else {
            fs::remove_file(link)
        }
    };
    #[cfg(not(windows))]
    let removed = fs::remove_file(link);

    removed.with_context(|| format!("Failed to remove link {}", link.display()))
}

#[cfg(unix)]
fn create_link(target: &Path, link: &Path, _protect: &mut dyn FnMut() -> Result<()>) -> Result<()> {
    Ok(make_symlink(target, link)?)
}

/// The one place that picks the link type: a junction only if Windows refuses a symlink.
#[cfg(windows)]
fn create_link(target: &Path, link: &Path, protect: &mut dyn FnMut() -> Result<()>) -> Result<()> {
    let Err(error) = make_symlink(target, link) else {
        return Ok(());
    };

    if let Some(drive) = link.parent().and_then(windows_volume::without_link_support) {
        return Err(error).with_context(|| {
            format!(
                "{} can't hold links (exFAT and FAT drives can't).\n\
                 Move the code repository to an NTFS drive.",
                drive.display()
            )
        });
    }
    // ERROR_PRIVILEGE_NOT_HELD
    if error.raw_os_error() != Some(1314) {
        return Err(error.into());
    }
    if !windows_volume::is_local(target) {
        let drive = windows_volume::root_of(target).unwrap_or_else(|| target.to_path_buf());
        return Err(error).with_context(|| {
            format!(
                "{} isn't a local drive, so linking to it needs Developer Mode.\n\n\
                 Turn it on in Settings > System > For developers, then run:\n    \
                 hyprlayer thoughts init",
                drive.display()
            )
        });
    }
    protect().map_err(|cause| {
        anyhow::anyhow!(offer_symlinks(&format!(
            "Windows refused a symlink, and a junction isn't safe here.\n{cause:#}"
        )))
    })?;
    Ok(create_junction(target, link)?)
}

fn is_junction(path: &Path) -> bool {
    matches!(junction_target(path), Ok(Some(_)))
}

/// Reads the junction itself, so it works when what it leads to is gone.
#[cfg(windows)]
pub fn junction_target(path: &Path) -> io::Result<Option<PathBuf>> {
    // Without Developer Mode, Git writes a tracked symlink as a plain file, which can't be read as one.
    if !fs::symlink_metadata(path)?.is_symlink() {
        return Ok(None);
    }
    match junction::get_target(path) {
        Ok(target) => Ok(Some(target)),
        // Only Windows' own errors carry a code; without one, it is another kind of link.
        Err(error) if error.raw_os_error().is_none() => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(not(windows))]
pub fn junction_target(_path: &Path) -> io::Result<Option<PathBuf>> {
    Ok(None)
}

/// Once Developer Mode is on, real symlinks end the risk; until then the junctions stay.
pub fn swap_junctions_for_symlinks(code_repo: &Path, notes_root: &Path) {
    let thoughts_dir = code_repo.join("thoughts");
    // A linked `thoughts/` would put the swap inside someone else's folder.
    if !fs::symlink_metadata(&thoughts_dir).is_ok_and(|metadata| metadata.is_dir()) {
        return;
    }
    let Ok(entries) = fs::read_dir(&thoughts_dir) else {
        return;
    };
    let junctions: Vec<_> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| is_junction(path))
        .collect();
    for link in junctions {
        if let Err(error) = swap_junction(&link, notes_root) {
            let refused = error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.raw_os_error() == Some(1314));
            if refused {
                return;
            }
            eprintln!(
                "{}",
                format!("Warning: kept the junction {}. {error:#}", link.display()).yellow()
            );
        }
    }
}

fn is_inside(path: &Path, root: &Path) -> bool {
    path.starts_with(plain_path(root))
        || matches!(
            (fs::canonicalize(path), fs::canonicalize(root)),
            (Ok(path), Ok(root)) if path.starts_with(&root)
        )
}

fn swap_junction(link: &Path, notes_root: &Path) -> Result<()> {
    let name = link.file_name().unwrap_or_default().to_string_lossy();
    // A crash mid-swap can leave a second junction under a temporary name.
    if let Some(real_name) = name.strip_prefix(OLD_LINK) {
        let current = link.with_file_name(real_name);
        if fs::symlink_metadata(&current).is_ok() {
            return remove_link_if_present(link);
        }
        fs::rename(link, &current)?;
        return swap_junction(&current, notes_root);
    }
    if name.starts_with(NEW_LINK) {
        return remove_link_if_present(link);
    }
    let Some(target) = stored_target(link).map(|target| plain_path(&target)) else {
        return Ok(());
    };
    // A junction to anywhere else is one the person made.
    if !is_inside(&target, notes_root) {
        return Ok(());
    }
    if !target.is_dir() {
        anyhow::bail!("The folder it points to isn't there");
    }
    replace_link(&target, link, &mut |target, new| {
        make_symlink(target, new)?;
        // Followed on purpose: a symlink that can't be opened mustn't replace a working junction.
        if !link_points_to(new, target) || !fs::metadata(new)?.is_dir() {
            anyhow::bail!("The symlink made to replace it doesn't work");
        }
        Ok(())
    })
}

fn make_symlink(target: &Path, link: &Path) -> io::Result<()> {
    #[cfg(windows)]
    return std::os::windows::fs::symlink_dir(target, link);
    #[cfg(not(windows))]
    return std::os::unix::fs::symlink(target, link);
}

/// Guards junctions that are already there; if it can't, it leaves them alone and says why.
#[must_use]
pub fn protect_existing_junctions(code_repo: &Path, notes_root: Option<&Path>) -> Option<String> {
    if !has_junction(code_repo) {
        return None;
    }
    let error = notes_guard::protect(code_repo, notes_root, Junctions::Existing).err()?;
    Some(junction_warning(&format!("{error:#}")))
}

/// The same warnings for `status`, which only looks and never writes.
pub fn junction_warnings(code_repo: &Path) -> Vec<String> {
    if !has_junction(code_repo) {
        return Vec::new();
    }
    let problems = notes_guard::problems(code_repo);
    if problems.is_empty() {
        return problems;
    }
    vec![junction_warning(&problems.join("\n\n"))]
}

fn has_junction(code_repo: &Path) -> bool {
    let thoughts_dir = code_repo.join("thoughts");
    is_junction(&thoughts_dir)
        || fs::read_dir(&thoughts_dir)
            .is_ok_and(|entries| entries.flatten().any(|entry| is_junction(&entry.path())))
}

fn junction_warning(problem: &str) -> String {
    offer_symlinks(&format!(
        "Warning: Git commands in this repository could delete your notes.\n\n{problem}"
    ))
    .yellow()
    .to_string()
}

/// Adds the way out, unless the problem already gives it.
fn offer_symlinks(problem: &str) -> String {
    let offer = notes_guard::TURN_ON_SYMLINKS;
    if problem.contains(offer) {
        problem.to_string()
    } else {
        format!("{problem}\n\nTo use real symlinks instead, {offer}")
    }
}

/// What `uninit` left in `thoughts/`.
#[derive(Default)]
pub struct Uninstalled {
    pub kept: Vec<PathBuf>,
    pub guard: Option<GuardAfter>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum GuardAfter {
    Removed,
    /// A junction someone else made may still need it.
    Kept,
}

/// Removes the links, search copies and guard Hyprlayer made, then the folder if that empties it.
pub fn remove_thoughts(
    thoughts_dir: &Path,
    mut roots: Vec<NotesRoot>,
    user: Option<&str>,
) -> Result<Uninstalled> {
    let mut result = Uninstalled::default();
    // A linked folder isn't Hyprlayer's, and neither is anything behind it.
    if !fs::symlink_metadata(thoughts_dir)?.is_dir() {
        result.kept.push(thoughts_dir.to_path_buf());
        return Ok(result);
    }

    let searchable = thoughts_dir.join("searchable");
    if fs::symlink_metadata(&searchable).is_ok_and(|metadata| metadata.is_symlink()) {
        remove_link_if_present(&searchable)?;
    }
    notes_guard::forget_searchable(thoughts_dir);
    // The config may have changed since, or be gone.
    roots.extend(NotesRoot::of_links(thoughts_dir));
    let sources = search_copies::Sources::of(thoughts_dir, &[]);
    result.kept = search_copies::clear(&searchable, &sources, &roots);

    for link in links_from_init(thoughts_dir, &roots, user)? {
        remove_link_if_present(&link)?;
    }
    for entry in fs::read_dir(thoughts_dir)? {
        let path = entry?.path();
        if is_half_made_link(&path) {
            fs::remove_dir(&path)?;
        }
    }
    let git_dir = thoughts_dir.join(".git");
    if notes_guard::is_finished_guard(thoughts_dir) {
        let needed = may_hold_junction(thoughts_dir);
        if !needed {
            fs::remove_dir_all(&git_dir)?;
        }
        result.guard = Some(if needed {
            GuardAfter::Kept
        } else {
            GuardAfter::Removed
        });
    }

    remove_system_files(&searchable, true);
    remove_system_files(thoughts_dir, false);
    result
        .kept
        .retain(|path| fs::symlink_metadata(path).is_ok());
    if fs::symlink_metadata(thoughts_dir).is_err() {
        return Ok(result);
    }
    let listed = !result.kept.is_empty();
    for entry in fs::read_dir(thoughts_dir)? {
        let path = entry?.path();
        if !(listed && path == searchable
            || result.guard == Some(GuardAfter::Kept) && path == git_dir)
        {
            result.kept.push(path);
        }
    }
    result.kept.sort();
    Ok(result)
}

/// Removes `dir` if nothing but files the system dropped in is left there, never through a link.
fn remove_system_files(dir: &Path, with_subfolders: bool) {
    let is_real_dir =
        |path: &Path| fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir());
    let list = || -> io::Result<Vec<_>> { fs::read_dir(dir)?.collect() };
    if !is_real_dir(dir) {
        return;
    }
    if with_subfolders {
        for entry in list().unwrap_or_default() {
            remove_system_files(&entry.path(), true);
        }
    }
    let Ok(entries) = list() else {
        return;
    };
    let only_system_files = entries.iter().all(|entry| {
        entry.file_type().is_ok_and(|kind| kind.is_file()) && is_system_file(&entry.file_name())
    });
    if only_system_files {
        for entry in entries {
            let _ = fs::remove_file(entry.path());
        }
        let _ = fs::remove_dir(dir);
    }
}

/// Looks through every folder without following links; one that can't be read may hold anything.
fn may_hold_junction(dir: &Path) -> bool {
    !matches!(find_junction(dir), Ok(None))
}

/// The first junction inside a folder, without following any link.
pub fn find_junction(dir: &Path) -> io::Result<Option<PathBuf>> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if junction_target(&path)?.is_some() {
            return Ok(Some(path));
        }
        if entry.file_type()?.is_dir()
            && let Some(found) = find_junction(&path)?
        {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// The links in `thoughts/` that lead where `init` points them.
fn links_from_init(
    thoughts_dir: &Path,
    roots: &[NotesRoot],
    user: Option<&str>,
) -> Result<Vec<PathBuf>> {
    let places: Vec<_> = roots
        .iter()
        .map(|root| {
            (
                root.path.join(&root.repos_dir),
                root.path.join(&root.global_dir),
            )
        })
        .collect();
    let user_linked = user.is_some_and(|user| {
        fs::symlink_metadata(thoughts_dir.join(user)).is_ok_and(|metadata| metadata.is_symlink())
    });

    let mut links = Vec::new();
    for entry in fs::read_dir(thoughts_dir)? {
        let entry = entry?;
        let (link, name) = (entry.path(), entry.file_name());
        let Some(target) = stored_target(&link) else {
            continue;
        };
        let temporary = name
            .to_str()
            .is_some_and(|name| name.starts_with(NEW_LINK) || name.starts_with(OLD_LINK));
        let from_init = if name == "global" {
            places.iter().any(|(_, global)| same_path(&target, global))
        } else {
            // With the user's own link there, another name is a link someone added.
            (name == "shared" || !user_linked || user.is_some_and(|user| name == user))
                && target.file_name() == Some(&name)
                && target
                    .ancestors()
                    .nth(2)
                    .is_some_and(|parent| places.iter().any(|(repos, _)| same_path(parent, repos)))
        };
        if temporary || from_init {
            links.push(link);
        }
    }
    Ok(links)
}

#[cfg(windows)]
fn create_junction(target: &Path, link: &Path) -> io::Result<()> {
    let was_absent = matches!(
        fs::symlink_metadata(link),
        Err(error) if error.kind() == io::ErrorKind::NotFound
    );
    junction::create(target, link).inspect_err(|error| {
        // `junction::create` makes the folder first and leaves it behind on failure.
        if was_absent
            && error.kind() != io::ErrorKind::AlreadyExists
            && fs::symlink_metadata(link).is_ok_and(|metadata| metadata.is_dir())
        {
            let _ = fs::remove_dir(link);
        }
    })
}

#[cfg(windows)]
mod windows_volume {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Component, Path, PathBuf, Prefix};
    use windows_sys::Win32::Storage::FileSystem::{
        GetDriveTypeW, GetVolumeInformationW, GetVolumePathNameW,
    };
    use windows_sys::Win32::System::SystemServices::FILE_SUPPORTS_REPARSE_POINTS;
    use windows_sys::Win32::System::WindowsProgramming::{
        DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOVABLE,
    };

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain([0]).collect()
    }

    /// The mount point holding `path`, such as `C:\`.
    pub fn root_of(path: &Path) -> Option<PathBuf> {
        let path = wide(&std::path::absolute(path).ok()?);
        let mut root = vec![0u16; path.len().max(261)];
        // SAFETY: `path` is NUL-terminated and `root` is as long as we say.
        let ok = unsafe {
            GetVolumePathNameW(
                path.as_ptr(),
                root.as_mut_ptr(),
                u32::try_from(root.len()).ok()?,
            )
        };
        if ok == 0 {
            return None;
        }
        let len = root.iter().position(|&unit| unit == 0)?;
        Some(OsString::from_wide(&root[..len]).into())
    }

    pub fn is_local(target: &Path) -> bool {
        // Canonicalizing shows a mapped drive, or a link to a share, as UNC.
        let real = std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
        let real = match real.components().next() {
            Some(Component::Prefix(prefix)) => match prefix.kind() {
                Prefix::UNC(..) | Prefix::VerbatimUNC(..) => return false,
                Prefix::VerbatimDisk(_) => real
                    .to_str()
                    .and_then(|path| path.strip_prefix(r"\\?\"))
                    .map_or_else(|| real.clone(), PathBuf::from),
                _ => real,
            },
            _ => real,
        };
        root_of(&real).is_some_and(|root| {
            // SAFETY: `wide` NUL-terminates.
            let kind = unsafe { GetDriveTypeW(wide(&root).as_ptr()) };
            matches!(kind, DRIVE_FIXED | DRIVE_REMOVABLE | DRIVE_RAMDISK)
        })
    }

    /// The drive holding `path`, if it is one that can't store links at all.
    pub fn without_link_support(path: &Path) -> Option<PathBuf> {
        let root = root_of(path)?;
        let mut flags = 0u32;
        // SAFETY: `wide` NUL-terminates; unused out-parameters are null with zero length.
        let ok = unsafe {
            GetVolumeInformationW(
                wide(&root).as_ptr(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut flags,
                std::ptr::null_mut(),
                0,
            )
        };
        (ok != 0 && flags & FILE_SUPPORTS_REPARSE_POINTS == 0).then_some(root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_mcp_env_pair_expands_value() {
        // Unique var name per test so parallel tests in this crate don't race
        // on the shared process environment.
        let key = "HYPRLAYER_TEST_RESOLVE_MCP_ENV_PAIR_SET";
        unsafe { std::env::set_var(key, "secret-xyz") };

        let pair = resolve_mcp_env_pair(key).unwrap();

        assert_eq!(pair, format!("{}=secret-xyz", key));
        // Regression guard: the old code passed `$NAME` verbatim, which
        // `claude mcp add` then stored as a literal placeholder.
        assert!(
            !pair.contains('$'),
            "env var must be expanded to its value, not stored as a literal placeholder: {pair}"
        );

        unsafe { std::env::remove_var(key) };
    }

    #[test]
    fn resolve_mcp_env_pair_errors_when_unset() {
        let key = "HYPRLAYER_TEST_RESOLVE_MCP_ENV_PAIR_UNSET";
        unsafe { std::env::remove_var(key) };

        let err = resolve_mcp_env_pair(key).unwrap_err();
        assert!(err.to_string().contains(key));
    }
}
