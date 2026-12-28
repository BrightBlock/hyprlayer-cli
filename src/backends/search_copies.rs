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

/// One file in the notes folder.
pub struct Note {
    /// Where it shows up in `thoughts/`.
    pub shown: PathBuf,
    pub real: PathBuf,
}

/// The notes `thoughts/` leads to. A person's links may lead anywhere, even into `searchable/`.
pub fn list_notes(thoughts_dir: &Path, roots: &[NotesRoot]) -> Result<Vec<Note>> {
    let mut search = Search {
        area: NotesArea::of(thoughts_dir, roots),
        visited: HashSet::new(),
        notes: Vec::new(),
    };
    let real = fs::canonicalize(thoughts_dir)
        .with_context(|| format!("Couldn't read {}", thoughts_dir.display()))?;
    search.collect(Path::new(""), &real)?;
    Ok(search.notes)
}

/// The folders that hold notes, with every link resolved.
pub struct NotesArea {
    folders: Vec<PathBuf>,
    /// Holds copies, never notes, even if it sits inside one of `folders`.
    searchable: Option<PathBuf>,
}

impl NotesArea {
    pub fn of(thoughts_dir: &Path, roots: &[NotesRoot]) -> Self {
        let searchable = thoughts_dir.join("searchable");
        let is_real =
            fs::symlink_metadata(&searchable).is_ok_and(|metadata| !metadata.is_symlink());
        let mut folders: Vec<PathBuf> = Vec::new();
        for folder in roots.iter().flat_map(NotesRoot::folders) {
            // Any of these can be a link itself, so being named inside another says nothing.
            if let Ok(folder) = fs::canonicalize(folder)
                && !folders.iter().any(|outer| folder.starts_with(outer))
            {
                folders.push(folder);
            }
        }
        Self {
            folders,
            searchable: fs::canonicalize(searchable).ok().filter(|_| is_real),
        }
    }

    /// `real` must be resolved already.
    pub fn contains(&self, real: &Path) -> bool {
        self.folders.iter().any(|folder| real.starts_with(folder)) && !self.is_searchable(real)
    }

    fn is_searchable(&self, real: &Path) -> bool {
        self.searchable
            .as_ref()
            .is_some_and(|searchable| real.starts_with(searchable))
    }

    fn ids(&self) -> HashSet<FileId> {
        let mut files = Vec::new();
        for folder in &self.folders {
            walk(folder, &mut Vec::new(), &mut files, &mut Vec::new());
        }
        files.retain(|file| !self.is_searchable(file));
        files.iter().filter_map(|file| file_id(file).ok()).collect()
    }
}

struct Search {
    area: NotesArea,
    visited: HashSet<PathBuf>,
    notes: Vec<Note>,
}

impl Search {
    fn collect(&mut self, shown: &Path, real: &Path) -> Result<()> {
        if self.area.is_searchable(real) || !self.visited.insert(real.to_path_buf()) {
            return Ok(());
        }
        for entry in
            fs::read_dir(real).with_context(|| format!("Couldn't read {}", real.display()))?
        {
            let entry = entry?;
            let file_name = entry.file_name();
            let name = file_name.to_string_lossy();
            if name.starts_with('.') || name == "CLAUDE.md" || name == "searchable" {
                continue;
            }

            let shown = shown.join(&file_name);
            let (mut real, mut kind) = (entry.path(), entry.file_type()?);
            if kind.is_symlink() {
                let followed = fs::canonicalize(&real)
                    .and_then(|real| fs::metadata(&real).map(|metadata| (real, metadata)));
                let Ok((target, metadata)) = followed else {
                    continue;
                };
                if !self.area.contains(&target) {
                    continue;
                }
                (real, kind) = (target, metadata.file_type());
            }
            if kind.is_dir() {
                self.collect(&shown, &real)?;
            } else if kind.is_file() && self.area.contains(&real) {
                self.notes.push(Note { shown, real });
            }
        }
        Ok(())
    }
}

/// What the copies were made from, read while the links in `thoughts/` still lead there.
pub struct Sources {
    ids: HashSet<FileId>,
    /// Each link's name and target.
    links: Vec<(PathBuf, PathBuf)>,
}

impl Sources {
    pub fn of(thoughts_dir: &Path, notes: &[Note]) -> Self {
        let ids = notes
            .iter()
            .filter_map(|note| file_id(&note.real).ok())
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

/// `path` as seen from `root`, even when what it leads to is gone.
pub fn path_inside(path: &Path, root: &Path) -> Option<PathBuf> {
    let strip = |path: &Path, root: &Path| path.strip_prefix(root).ok().map(Path::to_path_buf);
    let (path, root) = (plain_path(path), plain_path(root));
    strip(&path, &root).or_else(|| {
        let found = path
            .ancestors()
            .find_map(|above| Some((above, fs::canonicalize(above).ok()?)));
        let (above, real) = found?;
        let whole = real.join(path.strip_prefix(above).ok()?);
        strip(&whole, &fs::canonicalize(&root).ok()?)
    })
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
    if !files.is_empty() {
        let thoughts_dir = searchable.parent().unwrap_or(searchable);
        let ids = NotesArea::of(thoughts_dir, roots).ids();
        remove_where(&mut files, |file| is_one_of(file, &ids));
    }
    for root in roots {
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
                    Ok(kind) if kind.is_dir() && entry.file_name() != ".git" => {
                        walk(&path, dirs, files, other)
                    }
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

/// A copy has at least two names, so a file with one can only have been matched with itself.
fn is_one_of(file: &Path, ids: &HashSet<FileId>) -> bool {
    has_another_name(file).unwrap_or(false) && file_id(file).is_ok_and(|id| ids.contains(&id))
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

#[cfg(unix)]
fn has_another_name(file: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(file).map(|metadata| metadata.nlink() > 1)
}

#[cfg(windows)]
fn file_id(file: &Path) -> io::Result<FileId> {
    let info = file_information(file)?;
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Ok((u64::from(info.dwVolumeSerialNumber), index))
}

#[cfg(windows)]
fn has_another_name(file: &Path) -> io::Result<bool> {
    file_information(file).map(|info| info.nNumberOfLinks > 1)
}

/// Std's own accessors are unstable on Windows.
#[cfg(windows)]
fn file_information(
    file: &Path,
) -> io::Result<windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION> {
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
    Ok(info)
}
