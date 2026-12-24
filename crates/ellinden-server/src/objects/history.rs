use super::{BackendError, GitObjects, MAX_DEPTH, ObjectId, ObjectKind, invalid, validate_path};
use crate::responses::{CommitEntry, CommitSignature};
use time::{OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};

pub(crate) struct CommitPage {
    pub revision: ObjectId,
    pub commits: Vec<CommitEntry>,
    pub next: Option<ObjectId>,
}

impl GitObjects<'_> {
    pub(crate) async fn commit_page(
        &self,
        start: ObjectId,
        path: Option<&[u8]>,
        limit: usize,
    ) -> Result<CommitPage, BackendError> {
        let scan = if let Some(path) = path {
            validate_path(path)?;
            let depth = path.split(|b| *b == b'/').count();
            if depth > MAX_DEPTH + 1 {
                return Err(invalid("path", "Path exceeds the traversal limit"));
            }
            // Allow one parent beyond the last candidate within 600 object reads.
            (600 / (depth + 1) - 1).min(128)
        } else {
            limit
        };
        let mut current = self.commit(start).await?;
        let mut page = CommitPage {
            revision: current.commit_id.clone(),
            next: None,
            commits: Vec::new(),
        };
        let mut chain = Vec::new();
        let mut entry = match path {
            Some(path) => {
                self.path_entry(&current.tree_id, path, &mut chain, None)
                    .await?
            }
            None => None,
        };
        for _ in 0..scan {
            page.next = current.parent_commit_ids.first().cloned();
            let Some(parent) = &page.next else {
                if path.is_none() || entry.is_some() {
                    page.commits.push(current);
                }
                break;
            };
            if let Some(path) = path {
                let previous = self.commit(parent.clone()).await?;
                let prior = self
                    .path_entry(&previous.tree_id, path, &mut chain, entry.clone())
                    .await?;
                if prior != entry {
                    page.commits.push(current);
                    if page.commits.len() == limit {
                        break;
                    }
                }
                entry = prior;
                current = previous;
            } else {
                page.commits.push(current);
                if page.commits.len() == limit {
                    break;
                }
                current = self.commit(parent.clone()).await?;
            }
        }
        Ok(page)
    }

    async fn path_entry(
        &self,
        root: &ObjectId,
        path: &[u8],
        chain: &mut Vec<ObjectId>,
        cached: Option<(ObjectId, u32)>,
    ) -> Result<Option<(ObjectId, u32)>, BackendError> {
        let mut tree = root.clone();
        let mut parts = path.split(|b| *b == b'/').enumerate().peekable();
        while let Some((depth, name)) = parts.next() {
            // Equal trees at the same depth also share the remaining lookup, including misses.
            if chain.get(depth) == Some(&tree) {
                return Ok(cached);
            }
            let entry = self
                .entries(&tree)
                .await?
                .into_iter()
                .find(|e| e.path == name);
            if depth == chain.len() {
                chain.push(tree);
            } else {
                chain[depth] = tree;
            }
            match entry {
                Some(e) if parts.peek().is_none() => return Ok(Some((e.object_id, e.mode))),
                Some(e) if e.is_tree() => tree = e.object_id,
                _ => {
                    chain.truncate(depth + 1);
                    return Ok(None);
                }
            }
        }
        Ok(None)
    }

    async fn commit(&self, mut id: ObjectId) -> Result<CommitEntry, BackendError> {
        for _ in 0..32 {
            let object = self.read(&id).await?;
            match object.kind {
                ObjectKind::Commit => return parse_commit(id, object.bytes),
                ObjectKind::Tag => {
                    let tag = gix_object::TagRef::from_bytes(&object.bytes, gix_hash::Kind::Sha1)
                        .map_err(|_| BackendError::Internal)?;
                    id = tag
                        .target()
                        .to_string()
                        .parse()
                        .map_err(|_| BackendError::Internal)?;
                }
                _ => {
                    return Err(invalid(
                        "revision",
                        "Expected a commit or tag pointing to a commit",
                    ));
                }
            }
        }
        Err(invalid("revision", "Tag chain exceeds the traversal limit"))
    }
}

fn parse_commit(id: ObjectId, mut bytes: Vec<u8>) -> Result<CommitEntry, BackendError> {
    let commit = if let Ok(commit) = gix_object::CommitRef::from_bytes(&bytes, gix_hash::Kind::Sha1)
    {
        commit
    } else {
        // Non-numeric dates can make gix reject the entire signature before time parsing.
        for line in bytes
            .split_mut(|b| *b == b'\n')
            .take_while(|line| !line.is_empty())
        {
            if (line.starts_with(b"author ") || line.starts_with(b"committer "))
                && let Some(end) = line.iter().rposition(|b| *b == b'>')
                && !line[end + 1..]
                    .iter()
                    .all(|b| b.is_ascii_digit() || matches!(b, b' ' | b'\t' | b'+' | b'-'))
            {
                line[end + 1..].fill(b' ');
            }
        }
        gix_object::CommitRef::from_bytes(&bytes, gix_hash::Kind::Sha1)
            .map_err(|_| BackendError::Internal)?
    };
    let signature = |author: bool| -> Result<CommitSignature, BackendError> {
        let actor = if author {
            commit.author()
        } else {
            commit.committer()
        }
        .map_err(|_| BackendError::Internal)?;
        let date = actor.time().unwrap_or_default();
        let time = OffsetDateTime::from_unix_timestamp(date.seconds)
            .ok()
            .and_then(|t| t.checked_to_offset(UtcOffset::from_whole_seconds(date.offset).ok()?))
            .and_then(|t| t.format(&Rfc3339).ok())
            .unwrap_or_else(|| "1970-01-01T00:00:00Z".into());
        Ok(CommitSignature {
            name: String::from_utf8_lossy(actor.name).into_owned(),
            email: String::from_utf8_lossy(actor.email).into_owned(),
            time,
        })
    };
    const MAX_MESSAGE: usize = 4096;
    let raw = &commit.message[..commit.message.len().min(MAX_MESSAGE + 4)];
    let message = String::from_utf8_lossy(raw);
    let end = message.floor_char_boundary(MAX_MESSAGE);
    let oid = |id: gix_hash::ObjectId| id.to_string().parse().map_err(|_| BackendError::Internal);
    Ok(CommitEntry {
        commit_id: id,
        parent_commit_ids: commit.parents().map(oid).collect::<Result<_, _>>()?,
        tree_id: oid(commit.tree())?,
        author: signature(true)?,
        committer: signature(false)?,
        message: message[..end].to_owned(),
        message_truncated: end < message.len(),
        recorded_by: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_text_is_lossy_and_bounded_after_decoding() {
        let parse = |message: &[u8]| {
            let mut bytes = format!("tree {}\n", "1".repeat(40)).into_bytes();
            bytes.extend_from_slice(
                b"author A\xff <a\xfe> invalid\ncommitter C <c> 9223372036854775807 +0000\n\n",
            );
            bytes.extend_from_slice(message);
            parse_commit("2".repeat(40).parse().unwrap(), bytes).unwrap()
        };
        let short = parse(b"a\xffb\n");
        assert_eq!(short.message, "a\u{fffd}b\n");
        assert_eq!(short.author.name, "A\u{fffd}");
        assert_eq!(short.author.email, "a\u{fffd}");
        assert_eq!(short.author.time, "1970-01-01T00:00:00Z");
        assert_eq!(short.committer.time, short.author.time);
        assert!(
            serde_json::to_value(short)
                .unwrap()
                .get("message_truncated")
                .is_none()
        );
        assert!(!parse(&[b'a'; 4096]).message_truncated);
        let mut message = vec![b'a'; 4095];
        message.extend_from_slice("€".as_bytes());
        let long = parse(&message);
        assert!(long.message_truncated);
        assert_eq!(long.message.len(), 4095);
        assert_eq!(parse(&[0xff; 4096]).message.len(), 4095);
    }
}
