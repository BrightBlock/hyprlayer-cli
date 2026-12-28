//! Proves that notes are gone from disk before a sync commits them as deleted.

use anyhow::{Result, bail};
use git2::{Delta, Index, Repository};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, FileType, Metadata};
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::backends::common::is_system_file;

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
    let Some(top) = repo.workdir() else {
        bail!("The notes repository has no working folder");
    };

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
                    folder: top.join(note.parent().unwrap_or(Path::new(""))),
                    what: "can't be tracked by Git",
                    detail: format!("{} is still there.", top.join(&note).display()),
                }
            }
        };
        unproven += 1;
        problems.insert(problem.folder.clone(), problem);
    }
    if let Some(first) = problems.values().next() {
        // The desktop app may show only the first sentence.
        let others: Vec<_> = problems.keys().skip(1).take(5).collect();
        let others = match others.is_empty() {
            true => String::new(),
            false => format!(" The same goes for {}.", name_all(&others)),
        };
        bail!(
            "{} {}, so nothing was committed. Notes Git would have recorded as deleted, though \
             they may still exist: {unproven}. {}{others} Fix that, then sync again. If you meant \
             to remove them, commit that in the notes repository.",
            first.folder.display(),
            first.what,
            first.detail
        );
    }
    refuse_missing_folders(top, linked, &gone)
}

fn name_all(folders: &[&PathBuf]) -> String {
    let names: Vec<_> = folders.iter().map(|f| f.display().to_string()).collect();
    names.join(", ")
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
        let lost = gone.iter().filter(|note| is_under(note, missing)).count();
        if lost > 0 {
            bail!(
                "The notes in {} are missing, so nothing was committed. Notes Git would \
                 have recorded as deleted: {lost}. Bring the folder back, for example by reconnecting its \
                 drive or with `git restore` in the notes repository, then sync again. If you \
                 deleted them on purpose, run `hyprlayer thoughts uninit` in this repository \
                 first, or commit the deletion in the notes repository.",
                top.join(missing).display()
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
fn is_under(note: &Path, folder: &Path) -> bool {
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
