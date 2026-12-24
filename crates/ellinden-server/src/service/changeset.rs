use std::{collections::HashMap, time::Duration};

use ellinden_backend::{BackendError, CommitRequest, FileChange, FileMode};
use ellinden_protocol::{ApiError, ObjectId, bytes::decode_pair};
use serde_json::json;

use super::backend_error;
use crate::{
    objects::{GitObjects, validate_path},
    requests::{Edit, ExpectedTip, FileChange as Change, WriteChangeset},
    responses::{ChangedFile, Path},
    transport::MAX_API_BYTES,
};

/// The sizes in a response are a courtesy, and the repository stays locked meanwhile.
const SIZE_LOOKUP: Duration = Duration::from_secs(2);

pub(super) async fn parent(
    objects: &GitObjects<'_>,
    branch: &str,
    input: &WriteChangeset,
) -> Result<Option<ObjectId>, ApiError> {
    let editing = input
        .changes
        .iter()
        .any(|c| matches!(c, Change::Edit { .. }));
    match &input.expected {
        Some(ExpectedTip::Absent) if editing => {
            return Err(ApiError::invalid(
                "expected",
                "Edit requires an existing branch; omit expected or supply its tip",
            ));
        }
        Some(ExpectedTip::Absent) => return Ok(None),
        Some(ExpectedTip::At(id)) if !editing => return Ok(Some(id.clone())),
        _ => {}
    }
    let tip = objects
        .backend
        .list_refs(objects.repository, &[branch.to_owned()])
        .await
        .map_err(backend_error)?
        .refs
        .into_iter()
        .find(|r| r.name == branch)
        .map(|r| r.object_id);
    if editing && tip.is_none() {
        return Err(ApiError::invalid(
            "branch",
            "Choose an existing branch to edit",
        ));
    }
    // Check before matching so a stale or unknown parent cannot yield a match error.
    if let Some(ExpectedTip::At(id)) = &input.expected
        && tip.as_ref() != Some(id)
    {
        let mut error = backend_error(BackendError::StaleExpectation { actual: tip });
        error.details.insert("ref".into(), json!(branch));
        error.details.insert("expected".into(), json!(id));
        return Err(error);
    }
    Ok(tip)
}

pub(super) async fn resolve(
    objects: &GitObjects<'_>,
    parent: Option<&ObjectId>,
    changes: &[Change],
) -> Result<Vec<FileChange>, ApiError> {
    let limit = objects
        .backend
        .capabilities()
        .max_commit_request_bytes
        .min(MAX_API_BYTES as u64) as usize;
    let mut remaining = limit;
    // Bounds the work of one request: sixteen passes over the largest file, and
    // thousands over an ordinary one.
    let mut search = 16 * limit;
    let edited = changes
        .iter()
        .filter(|c| matches!(c, Change::Edit { .. }))
        .count();
    // Each file costs several reads of the parent commit while the repository is locked.
    if edited > 1000 {
        return Err(ApiError::invalid(
            "changes",
            "Edit at most 1000 files at once; split the request",
        ));
    }
    let has_edits = edited > 0;
    let mut seen = HashMap::new();
    let mut result = Vec::with_capacity(changes.len());
    for (i, change) in changes.iter().enumerate() {
        let (plain, encoded) = match change {
            Change::Put { path, path_b64, .. }
            | Change::Delete { path, path_b64 }
            | Change::Edit { path, path_b64, .. } => (path, path_b64),
        };
        let key = if encoded.is_some() {
            "path_b64"
        } else {
            "path"
        };
        let field = if has_edits {
            format!("changes[{i}].{key}")
        } else {
            "path".into()
        };
        let path = decode_pair(plain.as_deref(), encoded.as_deref(), &field)?;
        validate_path(&path).map_err(|e| match e {
            BackendError::InvalidRequest { reason, .. } => ApiError::invalid(&field, &reason),
            other => backend_error(other),
        })?;
        let editing = matches!(change, Change::Edit { .. });
        if has_edits
            && let Some(previous_edit) = seen.insert(path.clone(), editing)
            && (editing || previous_edit)
        {
            return Err(ApiError::invalid(
                &field,
                "Use one change per edited path; combine its edits",
            ));
        }
        let (contents, mode) = match change {
            Change::Delete { .. } => {
                result.push(FileChange::Delete { path });
                continue;
            }
            Change::Put {
                contents,
                contents_b64,
                mode,
                ..
            } => (
                decode_pair(
                    contents.as_deref(),
                    contents_b64.as_deref(),
                    &if has_edits {
                        format!("changes[{i}].contents")
                    } else {
                        "contents".into()
                    },
                )?,
                mode.unwrap_or(FileMode::Regular),
            ),
            Change::Edit { edits, .. } => {
                let prefix = format!("changes[{i}].edits");
                if edits.is_empty() {
                    return Err(ApiError::invalid(&prefix, "Supply at least one edit"));
                }
                let (entry, mut bytes) = objects
                    .file(parent.ok_or_else(super::internal)?, &path)
                    .await
                    .map_err(|e| path_error(e, &field))?;
                let mode = match entry.mode {
                    // Old repositories also hold modes such as 100664 and 100775. As in Git,
                    // only the owner's executable bit counts.
                    mode if mode & 0o170_000 != 0o100_000 => {
                        return Err(ApiError::invalid(
                            &field,
                            "Choose a regular or executable file; links cannot be edited",
                        ));
                    }
                    mode if mode & 0o100 != 0 => FileMode::Executable,
                    _ => FileMode::Regular,
                };
                for (j, edit) in edits.iter().enumerate() {
                    search = search.checked_sub(bytes.len()).ok_or_else(|| {
                        ApiError::invalid(
                            &prefix,
                            "Too many edits for files of this size; send fewer or use put",
                        )
                    })?;
                    tokio::task::yield_now().await;
                    let available = if j + 1 == edits.len() {
                        remaining
                    } else {
                        limit
                    };
                    bytes = replace(&bytes, edit, &format!("{prefix}[{j}]"), available, limit)?;
                }
                (bytes, mode)
            }
        };
        remaining = remaining
            .checked_sub(contents.len())
            .ok_or_else(|| too_large(limit))?;
        result.push(FileChange::Put {
            path,
            contents,
            mode,
        });
    }
    Ok(result)
}

fn path_error(error: BackendError, field: &str) -> ApiError {
    match error {
        BackendError::ObjectNotFound => {
            ApiError::invalid(field, "File not found; check the path or use put")
        }
        BackendError::InvalidRequest { .. } => ApiError::invalid(
            field,
            "Choose a regular or executable file within the path depth limit",
        ),
        other => backend_error(other),
    }
}

fn too_large(limit: usize) -> ApiError {
    backend_error(BackendError::TooLarge {
        limit: limit as u64,
    })
}

fn replace(
    bytes: &[u8],
    edit: &Edit,
    field: &str,
    available: usize,
    limit: usize,
) -> Result<Vec<u8>, ApiError> {
    replace_tracking(bytes, edit, field, available, limit, |_, _| {})
}

pub(super) fn replace_tracking(
    bytes: &[u8],
    edit: &Edit,
    field: &str,
    available: usize,
    limit: usize,
    mut copied: impl FnMut(std::ops::Range<usize>, usize),
) -> Result<Vec<u8>, ApiError> {
    let old = &decode_pair(
        edit.old.as_deref(),
        edit.old_b64.as_deref(),
        &format!("{field}.old"),
    )?;
    let new = &decode_pair(
        edit.new.as_deref(),
        edit.new_b64.as_deref(),
        &format!("{field}.new"),
    )?;
    let invalid = |reason: &str| ApiError::invalid(&format!("{field}.old"), reason);
    if old.is_empty() {
        return Err(invalid("Supply non-empty text to match"));
    }
    if old == new {
        return Err(ApiError::invalid(
            &format!("{field}.new"),
            "Supply text different from old",
        ));
    }
    if old.len() > bytes.len() {
        return Err(invalid("Not found in the file; read the file again"));
    }
    // KMP counts overlaps in linear time even on long runs of identical bytes.
    let mut prefix = vec![0; old.len()];
    let advance = |mut n: usize, byte: u8, prefix: &[usize]| {
        while n > 0 && old[n] != byte {
            n = prefix[n - 1];
        }
        n + usize::from(old[n] == byte)
    };
    for i in 1..old.len() {
        prefix[i] = advance(prefix[i - 1], old[i], &prefix);
    }
    let prefix = prefix.as_slice();
    let mut n = 0;
    let matches = bytes.iter().enumerate().filter_map(move |(i, &byte)| {
        n = advance(n, byte, prefix);
        if n != old.len() {
            return None;
        }
        n = if edit.replace_all { 0 } else { prefix[n - 1] };
        Some(i + 1 - old.len())
    });
    let count = matches.clone().count();
    if count == 0 {
        return Err(invalid("Not found in the file; read the file again"));
    }
    if count > 1 && !edit.replace_all {
        return Err(invalid(&format!(
            "Matches {count} places; include more surrounding text"
        )));
    }
    let size = new
        .len()
        .checked_mul(count)
        .and_then(|added| added.checked_add(bytes.len() - count * old.len()))
        .filter(|&size| size <= available)
        .ok_or_else(|| too_large(limit))?;
    let mut result = Vec::with_capacity(size);
    let mut start = 0;
    for offset in matches {
        copied(start..offset, result.len());
        result.extend_from_slice(&bytes[start..offset]);
        result.extend_from_slice(new);
        start = offset + old.len();
    }
    copied(start..bytes.len(), result.len());
    result.extend_from_slice(&bytes[start..]);
    Ok(result)
}

/// Sizes before and after, or `None` when they cannot be read quickly.
pub(super) async fn files(
    objects: &GitObjects<'_>,
    request: &CommitRequest,
) -> Option<Vec<ChangedFile>> {
    tokio::time::timeout(SIZE_LOOKUP, sizes(objects, request))
        .await
        .ok()?
        .ok()
}

async fn sizes(
    objects: &GitObjects<'_>,
    request: &CommitRequest,
) -> Result<Vec<ChangedFile>, BackendError> {
    let mut files = Vec::new();
    for change in request.changes.iter().take(100) {
        let (path, size) = match change {
            FileChange::Put { path, contents, .. } => (path, Some(contents.len())),
            FileChange::Delete { path } => (path, None),
        };
        let previous_size = match &request.expected_parent {
            Some(parent) if size.is_some() => match objects.file(parent, path).await {
                Ok((_, bytes)) => Some(bytes.len()),
                // Nothing there, or a submodule, which has no size.
                Err(BackendError::ObjectNotFound | BackendError::InvalidRequest { .. }) => None,
                Err(error) => return Err(error),
            },
            _ => None,
        };
        files.push(ChangedFile {
            path: Path::encode(path),
            size,
            previous_size,
        });
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use ellinden_protocol::ErrorCode;

    fn edit(old: &str, new: &str, replace_all: bool) -> Edit {
        Edit {
            old: Some(old.into()),
            old_b64: None,
            new: None,
            new_b64: Some(STANDARD.encode(new)),
            replace_all,
        }
    }

    #[test]
    fn matches_bytes_and_preserves_line_endings() {
        let bytes = b"\xffa\r\nb\r\n";
        let first = replace(bytes, &edit("a", "cd", false), "e", 8, 8).unwrap();
        assert_eq!(
            replace(&first, &edit("cd\r\nb", "x", false), "e", 8, 8).unwrap(),
            b"\xffx\r\n"
        );
        let latin = Edit {
            old: None,
            old_b64: Some(STANDARD.encode(b"\xffa")),
            new: Some("e".into()),
            new_b64: None,
            replace_all: false,
        };
        assert_eq!(replace(bytes, &latin, "e", 8, 8).unwrap(), b"e\r\nb\r\n");
        for all in [true, false] {
            let error = replace(bytes, &edit("a\nb", "x", all), "e", 8, 8).unwrap_err();
            assert_eq!(error.details["field"], "e.old");
            assert_eq!(
                error.details["reason"],
                "Not found in the file; read the file again"
            );
        }
    }

    #[test]
    fn counts_overlaps_but_replaces_disjoint_matches_from_the_left() {
        for (bytes, old, count, result) in [
            ("aaa", "aa", 2, "xa"),
            ("ababa", "aba", 2, "xba"),
            ("aaaa", "aa", 3, "xx"),
            ("ab-ab-ab", "ab", 3, "x-x-x"),
        ] {
            let error = replace(bytes.as_bytes(), &edit(old, "x", false), "e", 8, 8).unwrap_err();
            assert_eq!(
                error.details["reason"],
                format!("Matches {count} places; include more surrounding text")
            );
            assert_eq!(
                replace(bytes.as_bytes(), &edit(old, "x", true), "e", 8, 8).unwrap(),
                result.as_bytes()
            );
        }
    }

    #[test]
    fn rejects_empty_or_unchanged_matches_and_checks_growth() {
        for (old, field) in [("", "e.old"), ("a", "e.new")] {
            let error = replace(b"a", &edit(old, "a", true), "e", 8, 8).unwrap_err();
            assert_eq!(error.details["field"], field);
        }
        let large = edit("a", &"b".repeat(4097), true);
        let error = replace(&[b'a'; 4096], &large, "e", MAX_API_BYTES, MAX_API_BYTES).unwrap_err();
        assert_eq!(error.details["limit_bytes"], MAX_API_BYTES);
        let expand = edit("a", "abc", true);
        let error = replace(b"aaa", &expand, "e", 8, 12).unwrap_err();
        assert_eq!(error.code, ErrorCode::PayloadTooLarge);
        assert_eq!(error.details["limit_bytes"], 12);
        assert_eq!(replace(b"aaa", &expand, "e", 9, 12).unwrap(), b"abcabcabc");
        assert!(
            replace(b"aaa", &edit("a", "", true), "e", 0, 12)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn schema_and_decoder_reject_unknown_edit_fields() {
        let schema = crate::openapi::document();
        let schemas = &schema["components"]["schemas"];
        let variant = &schemas["FileChange"]["oneOf"][2];
        assert_eq!(variant["properties"]["action"]["const"], "edit");
        assert_eq!(variant["additionalProperties"], false);
        assert_eq!(variant["required"], json!(["action", "edits"]));
        assert_eq!(variant["properties"]["edits"]["minItems"], 1);
        assert_eq!(
            variant["oneOf"],
            json!([{"required":["path"]},{"required":["path_b64"]}])
        );
        assert_eq!(schemas["Edit"]["additionalProperties"], false);
        assert_eq!(schemas["Edit"]["properties"]["old"]["minLength"], 1);
        let change = json!({"action":"edit","path":"a","edits":[{"old":"a","new":"b","extra":1}]});
        assert!(serde_json::from_value::<Change>(change).is_err());
    }
}
