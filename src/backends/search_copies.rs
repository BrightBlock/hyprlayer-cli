//! The hard links `thoughts sync` keeps in `searchable/`, told apart from files a person put there.

use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::common::{NotesRoot, is_system_file, plain_path, stored_target};
use super::notes_guard::git;
use crate::git_ops::blob_ids;

/// Every name of one file shares this.
type FileId = (u64, u64);

/// Notes reached through `thoughts/`, relative to it.
pub fn list_notes(thoughts_dir: &Path) -> Result<Vec<PathBuf>> {
    let mut notes = Vec::new();
    collect_notes(thoughts_dir, thoughts_dir, &mut HashSet::new(), &mut notes)?;
    Ok(notes)
}

fn collect_notes(
    dir: &Path,
    base_dir: &Path,
    visited: &mut HashSet<PathBuf>,
    notes: &mut Vec<PathBuf>,
) -> Result<()> {
    if !visited.insert(fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())) {
        return Ok(());
    }
    for entry in fs::read_dir(dir).with_context(|| format!("Couldn't read {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        if name.starts_with('.') || name == "CLAUDE.md" || name == "searchable" {
            continue;
        }

        let file_type = entry.file_type()?;
        let (is_dir, is_file) = if file_type.is_symlink() {
            fs::metadata(&path)
                .map(|m| (m.is_dir(), m.is_file()))
                .unwrap_or((false, false))
        } else {
            (file_type.is_dir(), file_type.is_file())
        };
        if is_dir {
            collect_notes(&path, base_dir, visited, notes)?;
        } else if is_file {
            notes.extend(path.strip_prefix(base_dir).ok().map(Path::to_path_buf));
        }
    }
    Ok(())
}

/// What the copies were made from, read while the links in `thoughts/` still lead there.
#[derive(Default)]
pub struct Sources {
    ids: HashSet<FileId>,
    /// Each link's name and target.
    links: Vec<(PathBuf, PathBuf)>,
}

impl Sources {
    pub fn of(thoughts_dir: &Path, notes: &[PathBuf]) -> Self {
        let ids = notes
            .iter()
            .filter_map(|note| file_id(&thoughts_dir.join(note)).ok())
            .collect();
        let links = fs::read_dir(thoughts_dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| Some((entry.file_name().into(), stored_target(&entry.path())?)))
            .collect();
        Self { ids, links }
    }

    /// `shared/x` stands for `repos/<project>/shared/x`, whichever project `shared` leads to.
    fn note_for(&self, copy: &Path, root: &Path) -> Option<PathBuf> {
        self.links.iter().find_map(|(name, target)| {
            let rest = copy.strip_prefix(name).ok()?;
            Some(path_inside(target, root)?.join(rest))
        })
    }
}

fn path_inside(path: &Path, root: &Path) -> Option<PathBuf> {
    let strip = |path: &Path, root: &Path| path.strip_prefix(root).ok().map(Path::to_path_buf);
    strip(&plain_path(path), &plain_path(root))
        .or_else(|| strip(&fs::canonicalize(path).ok()?, &fs::canonicalize(root).ok()?))
}

/// Removes the copies in `searchable`, never through a link, and returns whatever had to stay.
pub fn clear(searchable: &Path, sources: &Sources, roots: &[NotesRoot]) -> Vec<PathBuf> {
    if !fs::symlink_metadata(searchable).is_ok_and(|metadata| metadata.is_dir()) {
        return Vec::new();
    }
    let (mut dirs, mut files, mut kept) = (Vec::new(), Vec::new(), Vec::new());
    walk(searchable, &mut dirs, &mut files, &mut kept);

    // `sync` never copies a name that starts with a dot.
    let (hidden, mut files): (Vec<_>, Vec<_>) = files.into_iter().partition(|file| {
        file.file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with('.') || is_system_file(name))
    });
    kept.extend(hidden);

    remove_where(&mut files, |file| is_one_of(file, &sources.ids));
    for root in roots {
        if !files.is_empty() {
            let ids = ids_under(root);
            remove_where(&mut files, |file| is_one_of(file, &ids));
        }
        // An editor or `git pull` that replaces a note leaves the copy alone with the old text.
        if !files.is_empty() {
            let recorded = recorded_in_history(root, sources, searchable, &files);
            remove_where(&mut files, |file| recorded.contains(file));
        }
    }
    kept.extend(files);
    for dir in dirs {
        // Refuses a folder that still holds something, which is the point.
        let _ = fs::remove_dir(dir);
    }
    kept.sort();
    kept
}

/// Lists folders after what they hold. Links and anything unreadable go to `other`.
fn walk(dir: &Path, dirs: &mut Vec<PathBuf>, files: &mut Vec<PathBuf>, other: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(dir).and_then(Iterator::collect::<io::Result<Vec<_>>>);
    match entries {
        Err(_) => other.push(dir.to_path_buf()),
        Ok(entries) => {
            for entry in entries {
                let path = entry.path();
                match entry.file_type() {
                    Ok(kind) if kind.is_dir() => walk(&path, dirs, files, other),
                    Ok(kind) if kind.is_file() => files.push(path),
                    _ => other.push(path),
                }
            }
        }
    }
    dirs.push(dir.to_path_buf());
}

fn remove_where(files: &mut Vec<PathBuf>, is_copy: impl Fn(&Path) -> bool) {
    files.retain(|file| !(is_copy(file) && fs::remove_file(file).is_ok()));
}

fn is_one_of(file: &Path, ids: &HashSet<FileId>) -> bool {
    file_id(file).is_ok_and(|id| ids.contains(&id))
}

fn ids_under(root: &NotesRoot) -> HashSet<FileId> {
    let mut files = Vec::new();
    for dir in [&root.repos_dir, &root.global_dir] {
        walk(
            &root.path.join(dir),
            &mut Vec::new(),
            &mut files,
            &mut Vec::new(),
        );
    }
    files.iter().filter_map(|file| file_id(file).ok()).collect()
}

/// The files whose exact text the notes repository once held for the same note.
fn recorded_in_history(
    root: &NotesRoot,
    sources: &Sources,
    searchable: &Path,
    files: &[PathBuf],
) -> HashSet<PathBuf> {
    let mut by_blob: HashMap<String, Vec<(PathBuf, &PathBuf)>> = HashMap::new();
    for file in files {
        let copy = file.strip_prefix(searchable).ok();
        let Some(note) = copy.and_then(|copy| sources.note_for(copy, &root.path)) else {
            continue;
        };
        for id in fs::read(file)
            .map(|text| blob_ids(&text))
            .unwrap_or_default()
        {
            by_blob.entry(id).or_default().push((note.clone(), file));
        }
    }
    if by_blob.is_empty() {
        return HashSet::new();
    }
    // The reflog still has what a rebase dropped from the branch.
    let log = git(&root.path)
        .args(["-c", "core.quotePath=false", "log", "--all", "--reflog"])
        .args(["-m", "--root", "--raw", "--no-abbrev", "--no-renames"])
        .args(["--relative", "--format="])
        .output();
    let Ok(log) = log else {
        return HashSet::new();
    };

    let mut found = HashSet::new();
    for line in String::from_utf8_lossy(&log.stdout).lines() {
        let Some((change, note)) = line.split_once('\t') else {
            continue;
        };
        for id in change.split(' ').skip(2).take(2) {
            for (expected, file) in by_blob.get(id).into_iter().flatten() {
                if expected == Path::new(note) {
                    found.insert((*file).clone());
                }
            }
        }
    }
    found
}

#[cfg(unix)]
fn file_id(file: &Path) -> io::Result<FileId> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(file).map(|metadata| (metadata.dev(), metadata.ino()))
}

/// Std's own accessors are unstable on Windows.
#[cfg(windows)]
fn file_id(file: &Path) -> io::Result<FileId> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let file = fs::File::open(file)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle outlives the call and `info` is a valid out-parameter.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Ok((u64::from(info.dwVolumeSerialNumber), index))
}
