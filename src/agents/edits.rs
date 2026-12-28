//! Finds what a person changed inside the store, and saves it before it is dropped.

use super::*;

/// The path is a file or link the person changed or added.
pub(super) struct StoreEdit {
    pub(super) path: PathBuf,
    generation: PathBuf,
    inside: PathBuf,
}

type KnownDigests = BTreeMap<String, BTreeSet<String>>;

/// Splits a store path into its generation and the rest.
fn split_store_path(path: &Path, store_root: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut parts = path.strip_prefix(store_root).ok()?.components();
    let first = parts.next()?.as_os_str();
    let mut generation = PathBuf::from(first);
    if first.to_string_lossy().starts_with(ACTIVATION_PREFIX) {
        generation.push(parts.next()?);
    }
    Some((generation, parts.as_path().to_path_buf()))
}

/// The harness's position in `[claude, codex]`, and its manifest key.
fn harness_key(inside: &Path) -> Option<(usize, PathBuf)> {
    let mut parts = inside.components();
    let harness = parts.next()?.as_os_str();
    let index = [AgentTool::Claude.harness_slug(), CODEX_HARNESS]
        .iter()
        .position(|slug| harness == *slug)?;
    Some((index, parts.as_path().to_path_buf()))
}

/// Never built from the tree: that would call every edit original.
fn own_digests(generation: &Path, harness: &str) -> Option<KnownDigests> {
    let manifest = read_staged_manifest(&generation.join(harness)).ok()??;
    (manifest.harness == harness).then(|| known_bundle_digests([manifest.files.as_slice()]))
}

enum Entry {
    Folder(Vec<std::ffi::OsString>),
    File(Vec<u8>),
    Other,
}

/// Follows no links. `None` if nothing is there.
fn read_entry(path: &Path) -> Result<Option<Entry>> {
    let failed = || format!("Failed to read {}", path.display());
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(failed),
    };
    if metadata_is_link(&metadata) {
        return Ok(Some(Entry::Other));
    }
    if metadata.is_dir() {
        let mut names = Vec::new();
        for entry in fs::read_dir(path).with_context(failed)? {
            let name = entry.with_context(failed)?.file_name();
            // Written by the OS just for looking at the folder.
            if name != ".DS_Store" && name != "Thumbs.db" {
                names.push(name);
            }
        }
        return Ok(Some(Entry::Folder(names)));
    }
    if metadata.is_file() {
        return Ok(Some(Entry::File(fs::read(path).with_context(failed)?)));
    }
    Ok(Some(Entry::Other))
}

/// Edits at or below one store path, judged by that generation's own manifest.
/// Without a usable one, all but the `known` bytes count, or nothing if `None`.
pub(super) fn store_edits(
    path: &Path,
    store_root: &Path,
    known: Option<[&KnownDigests; 2]>,
) -> Result<Vec<StoreEdit>> {
    let Some((generation, inside)) = split_store_path(path, store_root) else {
        return Ok(Vec::new());
    };
    let root = store_root.join(&generation);
    let own = [AgentTool::Claude.harness_slug(), CODEX_HARNESS]
        .map(|harness| own_digests(&root, harness));
    let is_ours = |inside: &Path, bytes: Option<&[u8]>| {
        let Some((index, key)) = harness_key(inside) else {
            return known.is_none();
        };
        if own[index].is_some() && key == Path::new(MANIFEST_FILE_NAME) {
            return true;
        }
        let Some(digests) = own[index].as_ref().or(known.map(|known| known[index])) else {
            return true;
        };
        manifest::relative_key(&key)
            .and_then(|key| digests.get(&key))
            .zip(bytes)
            .is_some_and(|(digests, bytes)| {
                digests
                    .iter()
                    .any(|digest| integrity::bytes_match_sha256(bytes, digest))
            })
    };

    let mut edits = Vec::new();
    let mut pending = vec![(path.to_path_buf(), inside)];
    while let Some((path, inside)) = pending.pop() {
        let bytes = match read_entry(&path) {
            Ok(None) => continue,
            Ok(Some(Entry::Folder(names))) => {
                pending.extend(names.iter().map(|n| (path.join(n), inside.join(n))));
                continue;
            }
            Ok(Some(Entry::File(bytes))) => Some(bytes),
            Ok(Some(Entry::Other)) => None,
            // Status lists what it can't prove unchanged; saving must stop.
            Err(_) if known.is_none() => None,
            Err(error) => return Err(error),
        };
        // The generation itself is a link: replacing it drops no bytes.
        if inside.as_os_str().is_empty() {
            continue;
        }
        if !is_ours(&inside, bytes.as_deref()) {
            edits.push(StoreEdit {
                path,
                generation: generation.clone(),
                inside,
            });
        }
    }
    edits.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(edits)
}

/// Every edit that `replaced` or `plans` take out of use, so none that is `still_linked`.
fn dropped_edits<'a>(
    store_root: &Path,
    replaced: &[PathBuf],
    still_linked: &[PathBuf],
    plans: impl IntoIterator<Item = &'a FarmPlan>,
    known: [&KnownDigests; 2],
) -> Result<Vec<StoreEdit>> {
    let mut dropped: BTreeSet<PathBuf> = replaced.iter().cloned().collect();
    for plan in plans.into_iter().filter(|plan| plan.active) {
        for change in &plan.changes {
            let (FarmChange::Link { live, .. } | FarmChange::Remove { live, .. }) = change;
            dropped.extend(
                store_target(live, store_root)
                    .filter(|target| !replaced.iter().any(|root| target.starts_with(root))),
            );
        }
    }
    // By path: one link can point inside another's folder.
    let mut edits = BTreeMap::new();
    for path in dropped {
        for edit in store_edits(&path, store_root, Some(known))? {
            if !still_linked.iter().any(|kept| edit.path.starts_with(kept)) {
                edits.insert(edit.path.clone(), edit);
            }
        }
    }
    Ok(edits.into_values().collect())
}

fn backups_root(store_root: &Path) -> PathBuf {
    store_root.with_file_name("agent-backups")
}

/// `<config>/agent-backups/<time>`, never shared with another call.
pub(super) fn new_backup_dir(
    store_root: &Path,
    transaction: &mut ActivationTransaction,
) -> Result<PathBuf> {
    let parent = backups_root(store_root);
    transaction.ensure_dir(&parent)?;
    let time = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    for attempt in 1.. {
        let dir = parent.join(match attempt {
            1 => time.clone(),
            _ => format!("{time}-{attempt}"),
        });
        match fs::create_dir(&dir) {
            Ok(()) => {
                transaction.log.push(Undo::Dir(dir.clone()));
                return Ok(dir);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error).with_context(|| format!("Failed to create {}", dir.display()));
            }
        }
    }
    unreachable!("every backup folder name is taken")
}

/// Best effort: a backup it can't read only means saving once more.
fn earlier_backups(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() && !metadata_is_link(&metadata) => {
                earlier_backups(&path, out)
            }
            Ok(_) => out.push(path),
            Err(_) => {}
        }
    }
}

fn same_content(a: &Path, b: &Path) -> bool {
    let content = |path: &Path| -> Option<(bool, Vec<u8>)> {
        if metadata_is_link(&fs::symlink_metadata(path).ok()?) {
            let target = fs::read_link(path).ok()?;
            return Some((true, target.into_os_string().into_encoded_bytes()));
        }
        Some((false, fs::read(path).ok()?))
    };
    content(a).is_some_and(|a| content(b) == Some(a))
}

/// Saves what is about to be dropped, and returns the line to print once that happened.
/// Must come before any change to a link, so that failing here changes nothing.
pub(super) fn save_dropped_edits<'a>(
    store_root: &Path,
    replaced: &[PathBuf],
    still_linked: &[PathBuf],
    plans: impl IntoIterator<Item = &'a FarmPlan>,
    known: [&KnownDigests; 2],
    into: Option<&Path>,
    transaction: &mut ActivationTransaction,
) -> Result<Option<String>> {
    // One flat message: startup prints only the outermost error.
    let stopped = |error: anyhow::Error| BackupFailed(format!("{error:#}"));
    let edits = dropped_edits(store_root, replaced, still_linked, plans, known).map_err(stopped)?;
    Ok(save_edits(&edits, store_root, into, transaction).map_err(stopped)?)
}

fn save_edits(
    edits: &[StoreEdit],
    store_root: &Path,
    into: Option<&Path>,
    transaction: &mut ActivationTransaction,
) -> Result<Option<String>> {
    if edits.is_empty() {
        return Ok(None);
    }
    let mut earlier = Vec::new();
    earlier_backups(&backups_root(store_root), &mut earlier);
    let new: Vec<&StoreEdit> = edits
        .iter()
        .filter(|edit| {
            let key = harness_key(&edit.inside).map_or(edit.inside.clone(), |(_, key)| key);
            !earlier
                .iter()
                .any(|saved| saved.ends_with(&key) && same_content(saved, &edit.path))
        })
        .collect();

    let count = |n: usize| format!("{n} edited agent file{}", if n == 1 { "" } else { "s" });
    let advice =
        "To keep a change for good, put the saved file in an agent or skill with a new name.";
    if new.is_empty() {
        return Ok(Some(format!(
            "Replaced {}, already saved in {}. {advice}",
            count(edits.len()),
            backups_root(store_root).display()
        )));
    }

    let dir = match into {
        Some(dir) => dir.to_path_buf(),
        None => new_backup_dir(store_root, transaction)?,
    };
    // Two versions can hold different edits under one name.
    let several = new.iter().any(|edit| edit.generation != new[0].generation);
    for edit in &new {
        let mut to = dir.clone();
        if several {
            to.push(&edit.generation);
        }
        match harness_key(&edit.inside) {
            Some((0, key)) => to.extend([Path::new(".claude"), &key]),
            Some((_, key)) => to.extend([Path::new(".codex"), &key]),
            None => to.push(&edit.inside),
        }
        if let Some(parent) = to.parent() {
            transaction.ensure_dir(parent)?;
        }
        transaction.log.push(Undo::Copied(to.clone()));
        copy_preserving(&edit.path, &to)
            .with_context(|| format!("Failed to copy {}", edit.path.display()))?;
    }
    let repeated = match edits.len() - new.len() {
        0 => String::new(),
        n => format!(" ({n} more already saved)"),
    };
    Ok(Some(format!(
        "Saved {}{repeated} in {} before replacing {}. {advice}",
        count(new.len()),
        dir.display(),
        if edits.len() == 1 { "it" } else { "them" }
    )))
}

#[derive(Debug, serde::Serialize)]
pub(super) struct Edited {
    pub(super) path: String,
    affects: Vec<&'static str>,
}

/// Installed files whose store copy was edited, one path each. Reads only.
pub(super) fn edited_in_place() -> Vec<Edited> {
    let (Ok(store_root), Ok(roots)) = (agent_store_root(), farm_roots()) else {
        return Vec::new();
    };
    // By store path: three folders share each skill.
    type Best = Option<(bool, usize, PathBuf)>;
    let mut found: BTreeMap<PathBuf, (Best, BTreeSet<&str>)> = BTreeMap::new();
    for (index, (root, (_, affects))) in roots.iter().zip(FARM_READERS).enumerate() {
        // Their own link into the store: what it holds are plain folders.
        let entries = match link_into_store(root, &store_root) {
            Some((_, target)) => vec![(root.clone(), target)],
            None => fs::read_dir(root)
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|entry| {
                    let target = store_target(&entry.path(), &store_root)?;
                    Some((entry.path(), target))
                })
                .collect(),
        };
        for (live, target) in entries {
            for edit in store_edits(&target, &store_root, None).unwrap_or_default() {
                let below = edit.path.strip_prefix(&target).unwrap_or(Path::new(""));
                let shown = match below.as_os_str().is_empty() {
                    true => live.clone(),
                    false => live.join(below),
                };
                // Under any other name its backup would be hard to find.
                let own_name = harness_key(&edit.inside).is_some_and(|(_, key)| {
                    root.parent().is_some_and(|home| shown == home.join(key))
                });
                let (rank, readers) = found.entry(edit.path).or_default();
                let this = (!own_name, index, shown);
                if rank.as_ref().is_none_or(|best| this < *best) {
                    *rank = Some(this);
                }
                readers.extend(affects);
            }
        }
    }
    let mut found: Vec<_> = found
        .into_values()
        .filter_map(|(best, readers)| Some((best?.2, readers)))
        .collect();
    found.sort();
    found
        .into_iter()
        .map(|(path, readers)| Edited {
            path: path.display().to_string(),
            affects: in_provider_order(|id| readers.contains(id)),
        })
        .collect()
}
