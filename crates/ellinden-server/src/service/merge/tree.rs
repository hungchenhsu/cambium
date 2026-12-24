use std::collections::BTreeMap;

use ellinden_backend::{BackendError, FileChange, FileMode, ObjectKind};
use ellinden_protocol::{ApiError, bytes::decode_pair};

use super::{backend_error, internal, lines};
use crate::{
    objects::{GitObjects, MAX_DEPTH, MAX_ENTRIES, MAX_PATH_BYTES, TreeEntry},
    requests::{Resolution, Side},
    responses::{ConflictKind, Contents, MergeBody, MergeConflict, MergeStatus, Path},
    transport::MAX_API_BYTES,
};

type Entries = [Option<TreeEntry>; 3];

/// Lines of the base times lines of both sides, over all files of one merge. Five files
/// of the largest size with nothing in common, or thousands of ordinary ones.
const MAX_LINE_WORK: u64 = 4_000_000_000;

fn unsupported(path: &[u8]) -> ApiError {
    backend_error(BackendError::UnsupportedPath {
        path: path.to_vec(),
    })
}

fn writable(path: &[u8], non_utf8: bool) -> bool {
    let options = gix_validate::path::component::Options {
        protect_windows: false,
        ..Default::default()
    };
    (non_utf8 || std::str::from_utf8(path).is_ok())
        && !path.contains(&b'\\')
        && !path.contains(&0)
        && path
            .split(|&b| b == b'/')
            .all(|part| gix_validate::path::component(part.into(), None, options).is_ok())
}

fn mode(entry: &TreeEntry, path: &[u8]) -> Result<FileMode, ApiError> {
    file_mode(entry)
        .or((entry.mode == 0o120000).then_some(FileMode::Symlink))
        .ok_or_else(|| unsupported(path))
}

/// Old repositories also hold modes such as 100664 and 100775. As in Git, only the
/// owner's executable bit counts.
fn file_mode(entry: &TreeEntry) -> Option<FileMode> {
    match entry.mode {
        mode if mode & 0o170_000 != 0o100_000 => None,
        mode if mode & 0o100 != 0 => Some(FileMode::Executable),
        _ => Some(FileMode::Regular),
    }
}

/// Whether writing `mode` would leave the entry as it is, but for an old spelling.
fn has_mode(entry: &TreeEntry, mode: FileMode) -> bool {
    entry.mode == mode.git_mode() || file_mode(entry) == Some(mode)
}

/// The mode for a path's contents: the side that changed it, or the one that exists.
fn merged_mode(entries: &Entries, field: &str) -> Result<FileMode, ApiError> {
    let [base, target, source] = entries.each_ref().map(|entry| {
        let entry = entry.as_ref()?;
        file_mode(entry).or((entry.mode == 0o120000).then_some(FileMode::Symlink))
    });
    let link = |mode| mode == FileMode::Symlink;
    match (target, source) {
        // The contents alone do not say which one they are meant for.
        (Some(t), Some(s)) if link(t) != link(s) => Err(ApiError::invalid(
            field,
            "Supply a mode; only one side is a symbolic link",
        )),
        (Some(t), Some(s)) => Ok(if base == Some(t) { s } else { t }),
        _ => Ok(target.or(source).unwrap_or(FileMode::Regular)),
    }
}

async fn blob(objects: &GitObjects<'_>, entry: &TreeEntry) -> Result<Vec<u8>, ApiError> {
    let object = objects
        .read(&entry.object_id)
        .await
        .map_err(backend_error)?;
    if object.kind != ObjectKind::Blob {
        return Err(internal());
    }
    Ok(object.bytes)
}

enum Choice {
    Keep,
    Source,
    Delete,
    Put(FileMode, Vec<u8>),
    Conflict(ConflictKind, Option<lines::Merged>),
}

async fn decide(
    objects: &GitObjects<'_>,
    path: &[u8],
    entries: &Entries,
    line_merged: &mut Vec<Path>,
    work: &mut u64,
) -> Result<Choice, ApiError> {
    use ConflictKind::*;
    let [base, target, source] = entries;
    let conflict = |kind| Ok(Choice::Conflict(kind, None));
    if base == target {
        return Ok(Choice::Source);
    }
    if let (Some(t), Some(s)) = (target, source)
        && t.is_tree() != s.is_tree()
    {
        return conflict(DirectoryAndFile);
    }
    if [base, target, source]
        .into_iter()
        .flatten()
        .any(|e| e.mode == 0o160000)
    {
        return conflict(Submodule);
    }
    let (Some(t), Some(s)) = (target, source) else {
        return conflict(ModifiedAndDeleted);
    };
    let Some(b) = base else {
        return conflict(AddedByBoth);
    };
    if [b, t, s].into_iter().any(|e| file_mode(e).is_none()) {
        return conflict(Type);
    }
    let merged_mode = merged_mode(entries, "source")?;
    if t.object_id == s.object_id || s.object_id == b.object_id {
        if has_mode(t, merged_mode) {
            return Ok(Choice::Keep);
        }
        return Ok(Choice::Put(merged_mode, blob(objects, t).await?));
    }
    if t.object_id == b.object_id {
        return Ok(Choice::Put(merged_mode, blob(objects, s).await?));
    }
    let mut texts = [b, t, s].map(|_| Vec::new());
    let mut counts = [0; 3];
    for (i, entry) in [b, t, s].into_iter().enumerate() {
        let bytes = blob(objects, entry).await?;
        if bytes[..bytes.len().min(8000)].contains(&0) {
            return conflict(Binary);
        }
        counts[i] = bytes.split_inclusive(|&b| b == b'\n').count();
        if bytes.len() > lines::MAX_BYTES || counts[i] > lines::MAX_LINES {
            return conflict(TooLarge);
        }
        texts[i] = bytes;
    }
    let cost = (counts[0] * (counts[1] + counts[2])) as u64;
    let Some(left) = work.checked_sub(cost) else {
        return conflict(TooLarge);
    };
    *work = left;
    let (merged, target) = tokio::task::spawn_blocking(move || {
        let [base, target, source] = texts;
        (lines::merge(&base, &target, &source), target)
    })
    .await
    .map_err(|_| internal())?;
    if merged.clean() {
        if line_merged.len() < 100 {
            line_merged.push(Path::encode(path));
        }
        if has_mode(t, merged_mode) && merged.bytes == target {
            return Ok(Choice::Keep);
        }
        Ok(Choice::Put(merged_mode, merged.bytes))
    } else {
        Ok(Choice::Conflict(Content, Some(merged)))
    }
}

fn report(
    result: &mut MergeBody,
    path: &[u8],
    entries: &Entries,
    kind: ConflictKind,
    merged: Option<lines::Merged>,
    budget: &mut usize,
) {
    result.conflict_count += 1;
    if result.conflicts.len() >= 100 {
        return;
    }
    let [base_blob_id, target_blob_id, source_blob_id] = entries.each_ref().map(|entry| {
        entry
            .as_ref()
            .filter(|e| !e.is_tree() && e.mode != 0o160000)
            .map(|e| e.object_id.clone())
    });
    let mut hunks_truncated = None;
    let hunks = merged.map(|file| {
        let mut left = 16 * 1024;
        let mut hunks = vec![];
        hunks_truncated = Some(false);
        for bytes in file.contexts() {
            if bytes.len() > left || bytes.len() > *budget {
                hunks_truncated = Some(true);
                break;
            }
            left -= bytes.len();
            *budget -= bytes.len();
            hunks.push(Contents::encode(bytes, false));
        }
        hunks
    });
    result.conflicts.push(MergeConflict {
        path: Path::encode(path),
        kind,
        base_blob_id,
        target_blob_id,
        source_blob_id,
        hunks,
        hunks_truncated,
    });
}

async fn resolve(
    index: usize,
    resolution: &Resolution,
    merged: Option<lines::Merged>,
    entries: &Entries,
    limit: usize,
    search: &mut usize,
) -> Result<Choice, ApiError> {
    Ok(match resolution {
        Resolution::Take {
            side: Side::Target, ..
        } => Choice::Keep,
        Resolution::Take {
            side: Side::Source, ..
        } => Choice::Source,
        Resolution::Delete { .. } => Choice::Delete,
        Resolution::Put {
            contents,
            contents_b64,
            mode,
            ..
        } => Choice::Put(
            match mode {
                Some(mode) => *mode,
                None => merged_mode(entries, &format!("resolutions[{index}].mode"))?,
            },
            decode_pair(contents.as_deref(), contents_b64.as_deref(), "contents")?,
        ),
        Resolution::Edit { edits, .. } => {
            let field = format!("resolutions[{index}].edits");
            let file = merged
                .ok_or_else(|| ApiError::invalid(&field, "Only content conflicts can be edited"))?;
            Choice::Put(
                merged_mode(entries, &field)?,
                file.resolve(edits, &field, limit, search).await?,
            )
        }
    })
}

pub(super) async fn compute(
    objects: &GitObjects<'_>,
    result: &mut MergeBody,
    resolutions: &[Resolution],
) -> Result<Vec<FileChange>, ApiError> {
    let mut unused = BTreeMap::new();
    for (i, resolution) in resolutions.iter().enumerate() {
        let (path, encoded) = match resolution {
            Resolution::Take { path, path_b64, .. }
            | Resolution::Edit { path, path_b64, .. }
            | Resolution::Delete { path, path_b64 }
            | Resolution::Put { path, path_b64, .. } => (path, path_b64),
        };
        let path = decode_pair(path.as_deref(), encoded.as_deref(), "resolutions.path")?;
        if unused.insert(path, (i, resolution)).is_some() {
            return Err(ApiError::invalid(
                "resolutions",
                "Supply one resolution per path",
            ));
        }
    }
    let caps = objects.backend.capabilities();
    let limit = caps.max_commit_request_bytes;
    let mut remaining = limit;
    let mut budget = 64 * 1024;
    // As in write_changeset, bounds the work of the edits in one request.
    let mut search = 16 * limit.min(MAX_API_BYTES as u64) as usize;
    let mut work = MAX_LINE_WORK;
    let mut changes = Vec::new();
    let mut visited = [0; 3];
    let mut pending = vec![];
    if result.merge_base_id != result.source_commit_id {
        let target = objects
            .root_tree(&result.target_commit_id)
            .await
            .map_err(backend_error)?;
        let source = objects
            .root_tree(&result.source_commit_id)
            .await
            .map_err(backend_error)?;
        if target != source {
            let base = objects
                .root_tree(&result.merge_base_id)
                .await
                .map_err(backend_error)?;
            pending.push((Vec::new(), 0, [Some(base), Some(target), Some(source)]));
        }
    }
    while let Some((prefix, depth, ids)) = pending.pop() {
        if ids[0] == ids[2] || ids[1] == ids[2] {
            continue;
        }
        if depth > MAX_DEPTH {
            return Err(ApiError::invalid(
                "source",
                "Tree exceeds the traversal limit",
            ));
        }
        let mut children = BTreeMap::<Vec<u8>, Entries>::new();
        let source_wins = ids[0] == ids[1];
        for (i, id) in ids.iter().enumerate() {
            if i == 0 && source_wins {
                continue;
            }
            let Some(id) = id else { continue };
            let entries = objects.entries(id).await.map_err(backend_error)?;
            visited[i] += entries.len();
            if visited[i] > MAX_ENTRIES {
                return Err(ApiError::invalid("source", "Tree exceeds the entry limit"));
            }
            if depth > 0 && entries.is_empty() {
                return Err(unsupported(&prefix[..prefix.len() - 1]));
            }
            for entry in entries {
                let row = children.entry(entry.path.clone()).or_default();
                if row[i].replace(entry).is_some() {
                    return Err(internal());
                }
            }
        }
        for (name, mut entries) in children {
            if source_wins {
                entries[0] = entries[1].clone()
            }
            let [base, target, source] = &entries;
            if target == source || source == base {
                continue;
            }
            let mut path = prefix.clone();
            path.extend(name);
            if path.len() > MAX_PATH_BYTES {
                return Err(unsupported(&path));
            }
            let is_dir = |entry: &Option<TreeEntry>| entry.as_ref().is_some_and(TreeEntry::is_tree);
            let descend = |mut path: Vec<u8>, nodes: [&Option<TreeEntry>; 3]| {
                path.push(b'/');
                (
                    path,
                    depth + 1,
                    nodes.map(|e| e.as_ref().map(|entry| entry.object_id.clone())),
                )
            };
            if entries.iter().flatten().all(TreeEntry::is_tree) {
                pending.push(descend(path, [base, target, source]));
                continue;
            }
            let choice =
                match decide(objects, &path, &entries, &mut result.line_merged, &mut work).await? {
                    Choice::Conflict(kind, merged) => {
                        let Some((i, resolution)) = unused.remove(&path) else {
                            report(result, &path, &entries, kind, merged, &mut budget);
                            continue;
                        };
                        let resolved =
                            resolve(i, resolution, merged, &entries, limit as usize, &mut search)
                                .await?;
                        if let Choice::Put(mode, contents) = &resolved
                            && let Some(t) = target
                            && has_mode(t, *mode)
                            && blob(objects, t).await? == *contents
                        {
                            continue;
                        }
                        resolved
                    }
                    other => other,
                };
            // Taking or deleting a directory replaces the whole subtree.
            // Diff it against the target without merging individual children.
            let choice = match choice {
                Choice::Keep => continue,
                Choice::Source if is_dir(source) => {
                    if target.is_some() && !is_dir(target) {
                        return Err(unsupported(&path));
                    }
                    pending.push(descend(path, [target, target, source]));
                    continue;
                }
                Choice::Source if source.is_none() => Choice::Delete,
                other => other,
            };
            if matches!(choice, Choice::Delete) && target.is_none() {
                continue;
            }
            if is_dir(target) {
                if !matches!(choice, Choice::Delete) {
                    return Err(unsupported(&path));
                }
                pending.push(descend(path, [target, target, &None]));
                continue;
            }
            let change = match choice {
                Choice::Delete => FileChange::Delete { path: path.clone() },
                Choice::Source => {
                    let entry = source.as_ref().ok_or_else(internal)?;
                    let mode = mode(entry, &path)?;
                    if target
                        .as_ref()
                        .is_some_and(|t| t.object_id == entry.object_id && has_mode(t, mode))
                    {
                        continue;
                    }
                    FileChange::Put {
                        path: path.clone(),
                        mode,
                        contents: blob(objects, entry).await?,
                    }
                }
                Choice::Put(mode, contents) => FileChange::Put {
                    path: path.clone(),
                    mode,
                    contents,
                },
                _ => return Err(internal()),
            };
            if !writable(&path, caps.non_utf8_paths) {
                return Err(unsupported(&path));
            }
            if let FileChange::Put { contents, .. } = &change {
                remaining = remaining
                    .checked_sub(contents.len() as u64)
                    .ok_or_else(|| backend_error(BackendError::TooLarge { limit }))?;
            }
            changes.push(change);
            if changes.len() > 1000 {
                return Err(ApiError::invalid(
                    "source",
                    "More than 1000 changed paths. Merge using Git",
                ));
            }
        }
    }
    if !unused.is_empty() {
        return Err(ApiError::invalid(
            "resolutions",
            "Resolve only paths with conflicts",
        ));
    }
    if !changes.is_empty() {
        result.status = MergeStatus::Squashed;
    }
    Ok(changes)
}
