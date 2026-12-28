//! Stops a sync before it commits something that would lose notes or the files behind a junction.

use anyhow::{Result, anyhow, bail};
use git2::{Delta, FileMode, Index, Repository};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, FileType, Metadata};
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::backends::common::{find_junction, is_system_file, junction_target};
use crate::commands::telemetry::hook::shell_quote;

/// Which index entries to look up on disk.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tracked {
    Links,
    /// Slower, so only once something has gone wrong.
    Everything,
}

/// Git on Windows takes a committed junction for a deleted link, and its advice empties the folder behind.
pub fn refuse_junctions(repo: &Repository, index: &Index, tracked: Tracked) -> Result<()> {
    let Some(top) = repo.workdir() else {
        return Ok(());
    };
    let head = repo.head().and_then(|head| head.peel_to_tree()).ok();
    let mut links: Vec<_> = index
        .iter()
        .filter(|entry| tracked == Tracked::Everything || entry.mode == u32::from(FileMode::Link))
        .map(|entry| PathBuf::from(String::from_utf8_lossy(&entry.path).into_owned()))
        .collect();
    // One just taken out of Git by hand is wiped by the next pull if the remote still has it.
    if let Some(head) = &head {
        let diff = repo.diff_tree_to_index(Some(head), Some(index), None)?;
        links.extend(
            diff.deltas()
                .filter(|delta| delta.status() == Delta::Deleted)
                .filter(|delta| delta.old_file().mode() == FileMode::Link)
                .filter_map(|delta| delta.old_file().path().map(Path::to_path_buf)),
        );
    }

    for link in links {
        let path = native(&top.join(&link));
        let target = match junction_target(&path) {
            Ok(None) => continue,
            Ok(Some(target)) => target,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            // An ordinary note that can't be read already has its own error.
            Err(_) if tracked == Tracked::Everything => continue,
            Err(error) => bail!(
                "{} can't be read, so nothing was committed.\n\
                 It may be a junction, which Git would use to delete the files behind it.\n\
                 The reason: {error}.",
                path.display()
            ),
        };
        let before = Index::open(repo.index()?.path().unwrap_or(Path::new("")))?;
        // Git itself may have followed the junction and tracked the files behind it.
        let tracked = before
            .iter()
            .any(|entry| Path::new(&*String::from_utf8_lossy(&entry.path)).starts_with(&link))
            || head
                .as_ref()
                .is_some_and(|head| head.get_path(&link).is_ok());
        let shown = path.display();
        let remove = remove_junction(&path, &target);
        let effect = if tracked {
            "\nGit already tracks this path. That sync removes for everyone what Git tracks there, \
             such as a note or someone else's link. Git's history keeps it."
        } else {
            ""
        };
        bail!(
            "{shown} is a junction, so nothing was committed.\n\n\
             Don't run `git stash`, `git restore`, `git checkout` or `git reset` in the notes \
             repository before you have fixed this: they can delete the files behind it.\n\n\
             {remove}\n\n\
             Then sync again.{effect}"
        );
    }
    Ok(())
}

fn remove_junction(path: &Path, target: &Path) -> String {
    format!(
        "To take the junction out of the notes folder, run this in Command Prompt or PowerShell:\n    \
         cmd /c rmdir \"{}\"\n\
         It keeps the files in {}.\n\
         If you still need the junction, make it again somewhere outside the notes folder.",
        path.display(),
        target.display()
    )
}

/// A path a pull would change, and whether it would put a file or link there.
pub struct Change {
    pub path: PathBuf,
    pub writes_file: bool,
}

/// Git on Windows deletes or overwrites the files behind a junction it pulls over, even an ignored one.
pub fn refuse_pull_over_junctions(top: &Path, changes: &[Change]) -> Result<()> {
    let mut plain_folders = HashSet::new();
    for change in changes {
        let mut path = native(top);
        let mut parts = change.path.components().peekable();
        while let Some(part) = parts.next() {
            path.push(part);
            if plain_folders.contains(&path) && parts.peek().is_some() {
                continue;
            }
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                // Git itself refuses a name Windows can't have.
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::InvalidFilename
                    ) =>
                {
                    break;
                }
                Err(error) => return Err(unreadable(&path, &error)),
            };
            if let Some(target) = junction_target(&path).map_err(|e| unreadable(&path, &e))? {
                return Err(in_the_way(&path, &target));
            }
            if !metadata.is_dir() {
                break;
            }
            if parts.peek().is_some() {
                plain_folders.insert(path.clone());
            } else if change.writes_file
                && let Some(inside) = find_junction(&path).map_err(|e| unreadable(&path, &e))?
            {
                let target = junction_target(&inside).map_err(|e| unreadable(&inside, &e))?;
                return Err(in_the_way(&inside, &target.unwrap_or_default()));
            }
        }
    }
    Ok(())
}

fn unreadable(path: &Path, error: &io::Error) -> anyhow::Error {
    anyhow!(
        "{} can't be read, so nothing was pulled.\n\
         The pull would write there, and it may be or hold a junction, which Git would use to \
         delete the files behind it.\n\
         Notes this computer has committed are kept, but not pushed.\n\
         The reason: {error}.",
        path.display()
    )
}

fn in_the_way(path: &Path, target: &Path) -> anyhow::Error {
    anyhow!(
        "{} is a junction where the pull would write, so nothing was pulled.\n\
         The files behind it are untouched. Notes this computer has committed are kept, but not \
         pushed.\n\n\
         Don't run `git pull`, `git stash`, `git restore`, `git checkout` or `git reset` in the \
         notes repository before you have fixed this: they can delete the files behind it.\n\n\
         {}\n\n\
         Then sync again.",
        path.display(),
        remove_junction(path, target)
    )
}

/// Git's paths use `/`, which Windows commands can take for an option.
fn native(path: &Path) -> PathBuf {
    path.components().collect()
}

/// `index` is what would be committed; `linked` are the folders `thoughts/` leads to.
pub fn refuse_unproven(repo: &Repository, index: &Index, linked: &[PathBuf]) -> Result<()> {
    let head = match repo.head() {
        Ok(head) => head.peel_to_tree()?,
        Err(error) if error.code() == git2::ErrorCode::UnbornBranch => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let diff = repo.diff_tree_to_index(Some(&head), Some(index), None)?;
    let paths = |status: Delta| {
        diff.deltas()
            .filter(move |delta| delta.status() == status)
            .filter_map(move |delta| {
                let file = match status {
                    Delta::Deleted => delta.old_file(),
                    _ => delta.new_file(),
                };
                file.path().map(Path::to_path_buf)
            })
    };
    let Some(top) = repo.workdir().map(native) else {
        bail!("The notes repository has no working folder");
    };
    let top = top.as_path();

    let mut disk = Disk::new(top);
    let mut before = None;
    let mut added = None;
    let mut problems = BTreeMap::new();
    let mut unproven = 0;
    let mut gone = Vec::new();
    for note in paths(Delta::Deleted) {
        // A note replaced by a link is reported as deleted and added.
        if index.get_path(&note, 0).is_some() {
            continue;
        }
        let problem = match disk.look_for(&note) {
            Found::Nothing => {
                gone.push(note);
                continue;
            }
            Found::Unknown(problem) => problem,
            Found::File(metadata) => {
                let added = added.get_or_insert_with(|| {
                    paths(Delta::Added)
                        .filter_map(|path| {
                            let metadata = fs::symlink_metadata(top.join(&path)).ok()?;
                            Some(identity(&path, &metadata))
                        })
                        .collect::<HashSet<_>>()
                });
                // The same file under a name that differs only in case or in how accents are stored.
                if added.contains(&identity(&note, &metadata)) {
                    continue;
                }
                if before.is_none() {
                    before = Some(Index::open(repo.index()?.path().unwrap_or(Path::new("")))?);
                }
                let was_tracked = before
                    .as_ref()
                    .is_some_and(|before| before.get_path(&note, 0).is_some());
                // Someone took it out of Git on purpose and kept the file.
                if !was_tracked && repo.is_path_ignored(&note)? {
                    continue;
                }
                Problem {
                    folder: native(&top.join(note.parent().unwrap_or(Path::new("")))),
                    what: "can't be tracked by Git",
                    detail: format!("{} is still there.", native(&top.join(&note)).display()),
                }
            }
        };
        unproven += 1;
        problems.insert(problem.folder.clone(), problem);
    }
    if let Some(first) = problems.values().next() {
        // The desktop app may show only the first line.
        let others = problems.keys().skip(1).map(|f| f.display().to_string());
        let others: Vec<_> = others.collect();
        let others = match others.is_empty() {
            true => String::new(),
            false => format!("\nThe same goes for:\n{}", list_some(&others)),
        };
        bail!(
            "{} {}, so nothing was committed.\n\
             {}\n\
             Notes Git would have recorded as deleted, though they may still exist: {unproven}.\
             {others}\n\n\
             Fix that, then sync again.\n\n\
             If you meant to remove them, commit that in the notes repository.",
            first.folder.display(),
            first.what,
            first.detail
        );
    }
    refuse_missing_folders(top, linked, &gone)
}

/// Capped, because the desktop app shows only the end of a long message.
pub fn list_some(items: &[String]) -> String {
    const MOST: usize = 500;
    let mut list = String::new();
    for (shown, item) in items.iter().enumerate() {
        if shown > 0 && list.len() + item.len() > MOST {
            return format!("{list}  and {} more", items.len() - shown);
        }
        list += &format!("  {item}\n");
    }
    list.trim_end().to_string()
}

/// A drive that isn't mounted leaves an empty folder, where every note looks deleted.
pub fn refuse_missing_folders(top: &Path, linked: &[PathBuf], gone: &[PathBuf]) -> Result<()> {
    for folder in linked {
        if gone.is_empty() || fs::metadata(top.join(folder)).is_ok_and(|found| found.is_dir()) {
            continue;
        }
        // An empty folder above it means more went missing than this project.
        let mut missing = folder.as_path();
        while let Some(above) = missing
            .parent()
            .filter(|above| *above != Path::new("") && holds_nothing(&top.join(above)))
        {
            missing = above;
        }
        let mut lost = gone.iter().filter(|note| is_under(note, missing));
        if let Some(note) = lost.next() {
            // Spelled the way Git tracks it, or Git may not find it.
            let depth = missing.components().count();
            let names: Vec<_> = note
                .components()
                .take(depth)
                .map(|part| part.as_os_str().to_string_lossy())
                .collect();
            let restore = format!(
                "git --literal-pathspecs restore -- {}",
                shell_quote(&names.join("/"))
            );
            bail!(
                "The notes in {} are missing, so nothing was committed.\n\
                 Notes Git would have recorded as deleted: {}.\n\n\
                 To bring them back, reconnect the drive, or run this in {}:\n    \
                 {restore}\n\
                 Then sync again.\n\n\
                 If you deleted them on purpose, run this in this repository first:\n    \
                 hyprlayer thoughts uninit\n\
                 or commit the deletion in the notes repository.",
                native(&top.join(missing)).display(),
                lost.count() + 1,
                native(top).display()
            );
        }
    }
    Ok(())
}

fn holds_nothing(folder: &Path) -> bool {
    match fs::read_dir(folder) {
        Ok(entries) => entries
            .flatten()
            .all(|entry| is_system_file(&entry.file_name())),
        Err(error) => error.kind() == io::ErrorKind::NotFound,
    }
}

/// Ignores case, because a folder that is gone can't be asked how it was spelled.
pub fn is_under(note: &Path, folder: &Path) -> bool {
    let lower = |path: &Path| PathBuf::from(path.to_string_lossy().to_lowercase());
    lower(note).starts_with(lower(folder))
}

struct Problem {
    folder: PathBuf,
    what: &'static str,
    detail: String,
}

enum Found {
    Nothing,
    File(Metadata),
    Unknown(Problem),
}

/// Remembers each folder's listing, so thousands of deleted notes stay cheap.
struct Disk<'a> {
    top: &'a Path,
    folders: HashMap<PathBuf, Result<HashMap<OsString, FileType>, String>>,
}

impl<'a> Disk<'a> {
    fn new(top: &'a Path) -> Self {
        let folders = HashMap::new();
        Self { top, folders }
    }

    /// Lists every folder on the way: one that can be entered but not listed hides its notes.
    fn look_for(&mut self, note: &Path) -> Found {
        let mut parts = note.components().peekable();
        let mut folder = PathBuf::new();
        while let Some(part) = parts.next() {
            let Component::Normal(name) = part else {
                return Found::Unknown(unread(self.top, "it holds an unusual path"));
            };
            let path = folder.join(name);
            let top = self.top;
            let full = top.join(&path);
            let kind = match self.list(&folder) {
                Err(problem) => return Found::Unknown(unread(&top.join(&folder), problem)),
                Ok(names) => names.get(name).copied(),
            };
            let metadata = || fs::symlink_metadata(&full);
            let failed = |error: io::Error| Found::Unknown(unread(&full, &error.to_string()));
            let kind = match kind {
                Some(kind) => kind,
                // Disks that ignore case can still find it under another spelling.
                None => match metadata() {
                    Ok(metadata) => metadata.file_type(),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => return Found::Nothing,
                    Err(error) => return failed(error),
                },
            };
            if parts.peek().is_none() {
                return if kind.is_dir() {
                    Found::Nothing
                } else {
                    metadata().map_or_else(failed, Found::File)
                };
            }
            if !kind.is_dir() {
                // The notes may live on behind the link, and Git would keep only the link.
                return if kind.is_symlink() {
                    Found::Unknown(Problem {
                        folder: full,
                        what: "is now a link",
                        detail: "Git doesn't track what is behind a link.".to_string(),
                    })
                } else {
                    Found::Nothing
                };
            }
            folder = path;
        }
        Found::Nothing
    }

    fn list(&mut self, folder: &Path) -> &Result<HashMap<OsString, FileType>, String> {
        let top = self.top;
        self.folders.entry(folder.to_path_buf()).or_insert_with(|| {
            let folder = top.join(folder);
            fs::read_dir(&folder)
                .and_then(|entries| {
                    entries
                        .map(|entry| {
                            let entry = entry?;
                            Ok((entry.file_name(), entry.file_type()?))
                        })
                        .collect()
                })
                .map_err(|error| error.to_string())
        })
    }
}

fn unread(folder: &Path, reason: &str) -> Problem {
    Problem {
        folder: folder.to_path_buf(),
        what: "can't be read",
        detail: format!("The reason: {reason}."),
    }
}

#[cfg(unix)]
fn identity(_path: &Path, metadata: &Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (metadata.dev(), metadata.ino())
}

/// Windows only ever finds a file under another spelling by ignoring case.
#[cfg(windows)]
fn identity(path: &Path, _metadata: &Metadata) -> String {
    path.to_string_lossy().replace('\\', "/").to_lowercase()
}
