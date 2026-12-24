use super::{App, backend_error, backend_id, decode_cursor, encode_cursor, store_error};
use crate::{objects::GitObjects, requests::ListCommits, responses::CommitsBody};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ellinden_protocol::{ApiError, ErrorCode, ObjectId, Principal, bytes::decode_pair};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CommitCursor {
    binding: String,
    revision: ObjectId,
    next: ObjectId,
}

impl App {
    pub(super) async fn list_commits(
        &self,
        principal: &Principal,
        input: &ListCommits,
    ) -> Result<Value, ApiError> {
        if !(1..=100).contains(&input.limit) {
            return Err(ApiError::invalid("limit", "Expected 1 to 100"));
        }
        let repository = self
            .readable_repository(principal, &input.repository_id)
            .await?;
        self.check_branch_available(&repository, &input.revision)
            .await?;
        let path = match (input.path.as_deref(), input.path_b64.as_deref()) {
            (None, None) => None,
            (plain, encoded) => Some(decode_pair(plain, encoded, "path")?),
        };
        // A valid path alone can exceed the cursor size limit.
        let binding = |revision: &ObjectId, next: &ObjectId| {
            let query = json!([
                principal.tenant_id,
                repository.id,
                input.revision,
                path,
                revision,
                next
            ]);
            URL_SAFE_NO_PAD.encode(Sha256::digest(query.to_string()))
        };
        let backend_id = backend_id(&repository)?;
        let backend = self.backend_for(&backend_id).await?;
        let objects = GitObjects {
            backend: backend.as_ref(),
            repository: &backend_id,
        };
        let cursor = input
            .page_token
            .as_deref()
            .map(decode_cursor::<CommitCursor>)
            .transpose()?;
        let start = match &cursor {
            Some(cursor) => {
                if cursor.binding != binding(&cursor.revision, &cursor.next) {
                    return Err(ApiError::invalid(
                        "page_token",
                        "Cursor belongs to a different request",
                    ));
                }
                cursor.next.clone()
            }
            None => objects
                .resolve(&input.revision)
                .await
                .map_err(backend_error)?,
        };
        let mut page = objects
            .commit_page(start, path.as_deref(), input.limit as usize)
            .await
            .map_err(backend_error)?;
        let revision = cursor.map_or(page.revision, |c| c.revision);
        for commit in &mut page.commits {
            commit.recorded_by = match self
                .store
                .get_commit_provenance(&principal.tenant_id, &repository.id, &commit.commit_id)
                .await
            {
                Ok(record) => Some(record.recorded_by),
                Err(error) if error.code() == ErrorCode::NotFound => None,
                Err(error) => return Err(store_error(error)),
            };
        }
        let next_page_token = match page.next {
            Some(next) => Some(encode_cursor(&CommitCursor {
                binding: binding(&revision, &next),
                revision: revision.clone(),
                next,
            })?),
            None => None,
        };
        Ok(json!(CommitsBody {
            commits: page.commits,
            revision,
            truncated: next_page_token.is_some(),
            next_page_token,
        }))
    }
}
