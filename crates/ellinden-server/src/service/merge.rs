mod lines;
mod tree;

use super::*;
use body::{MergeBody, MergeStatus};
use ellinden_backend::{RefExpectation, RefRejection, RefUpdate};

#[derive(Serialize, Deserialize)]
struct Snapshot {
    source: ObjectId,
    target: ObjectId,
    writer: GitIdentity,
}

fn conflict(name: &str, expected: &ObjectId, actual: Option<ObjectId>) -> ApiError {
    let mut error = backend_error(BackendError::StaleExpectation { actual });
    error.details.insert("ref".into(), json!(name));
    error.details.insert("expected".into(), json!(expected));
    error
}

impl App {
    pub(super) async fn merge_branch(
        &self,
        principal: &Principal,
        input: &requests::MergeBranch,
        reservation: Option<&Reservation<'_>>,
    ) -> Result<Value, ApiError> {
        let repository = self
            .readable_repository(principal, &input.repository_id)
            .await?;
        if repository.fenced {
            return Err(ApiError::new(ErrorCode::RepositoryBusy));
        }
        let source = validate_branch(&input.source)?;
        let target = validate_branch(
            input
                .target
                .as_deref()
                .unwrap_or(&repository.default_branch),
        )?;
        if source == target {
            return Err(ApiError::invalid("source", "Choose two different branches"));
        }
        if !input.resolutions.is_empty()
            && (input.expected_source.is_none() || input.expected_target.is_none())
        {
            return Err(ApiError::invalid(
                "resolutions",
                "Supply expected_source and expected_target",
            ));
        }
        let claims = provenance_claims(input.provenance.as_ref())?;
        self.check_branch_available(&repository, &source).await?;
        self.check_branch_available(&repository, &target).await?;
        let id = backend_id(&repository)?;
        let backend = self.backend_for(&id).await?;
        let objects = GitObjects {
            backend: backend.as_ref(),
            repository: &id,
        };
        let snapshot: Snapshot = if let Some(saved) = reservation.and_then(|r| r.saved.as_ref()) {
            serde_json::from_value(saved.clone()).map_err(|_| internal())?
        } else {
            let refs = backend
                .list_refs(&id, &[source.clone(), target.clone()])
                .await
                .map_err(backend_error)?;
            let tip = |name: &str, expected: Option<&ObjectId>| {
                let actual = refs
                    .refs
                    .iter()
                    .find(|r| r.name == name)
                    .map(|r| r.object_id.clone());
                if let Some(expected) = expected
                    && actual.as_ref() != Some(expected)
                {
                    return Err(conflict(name, expected, actual));
                }
                actual.ok_or_else(|| ApiError::new(ErrorCode::NotFound))
            };
            let snapshot = Snapshot {
                source: tip(&source, input.expected_source.as_ref())?,
                target: tip(&target, input.expected_target.as_ref())?,
                writer: self.writer(principal).await?,
            };
            if let Some(r) = reservation {
                self.save(r, &json!(snapshot)).await?;
            }
            snapshot
        };
        let bases = backend
            .merge_bases(&id, &snapshot.target, &snapshot.source)
            .await
            .map_err(backend_error)?;
        if bases.incomplete || bases.bases.len() != 1 {
            return Err(ApiError::invalid(
                "source",
                "Expected one complete merge base. Merge using Git",
            ));
        }
        let mut result = MergeBody {
            status: MergeStatus::UpToDate,
            commit_id: (!input.dry_run).then(|| snapshot.target.clone()),
            target_commit_id: snapshot.target,
            source_commit_id: snapshot.source,
            merge_base_id: bases.bases[0].clone(),
            conflict_count: 0,
            conflicts: vec![],
            line_merged: vec![],
            provenance_recorded: None,
            path_collision_check_complete: None,
            warnings: vec![],
        };
        // A fast-forward only moves the branch, so nothing is compared and no limit applies.
        let changes = if result.merge_base_id == result.target_commit_id
            && result.source_commit_id != result.target_commit_id
            && input.resolutions.is_empty()
        {
            result.status = MergeStatus::FastForward;
            Vec::new()
        } else {
            tree::compute(&objects, &mut result, &input.resolutions).await?
        };
        if result.conflict_count > 0 {
            result.status = MergeStatus::Conflicts;
            return Ok(json!(result));
        }
        if result.status == MergeStatus::UpToDate {
            return Ok(json!(result));
        }
        let old = &result.target_commit_id;
        let new = &result.source_commit_id;
        let request = if result.status == MergeStatus::Squashed {
            let request = CommitRequest {
                branch: target.clone(),
                expected_parent: Some(old.clone()),
                message: input
                    .message
                    .clone()
                    .unwrap_or_else(|| format!("Merge {source} at {new} into {target}\n")),
                author: snapshot.writer.clone(),
                committer: snapshot.writer,
                changes,
            };
            if request.message.contains('\0') {
                return Err(ApiError::invalid(
                    "message",
                    "A commit message cannot contain NUL",
                ));
            }
            Some(request)
        } else {
            None
        };
        if input.dry_run {
            return Ok(json!(result));
        }
        let reservation = reservation.ok_or_else(internal)?;
        self.check_branch_available(&repository, &source).await?;
        self.check_branch_available(&repository, &target).await?;
        let commit = if let Some(request) = request {
            let written = backend
                .create_commit(&id, &request)
                .await
                .map_err(|e| match e {
                    BackendError::StaleExpectation { actual } => conflict(&target, old, actual),
                    other => backend_error(other),
                })?;
            result.provenance_recorded = Some(
                self.record_provenance(
                    principal,
                    &repository.id,
                    &written.commit_id,
                    &claims,
                    reservation.request_id,
                )
                .await,
            );
            written.commit_id
        } else {
            fast_forward(&objects, &target, old, new).await?;
            new.clone()
        };
        let _ = self
            .store
            .record_branch_activity(principal, &repository.id, &[target], self.clock.now_ms())
            .await;
        result.path_collision_check_complete = Some(match objects.tree(&commit, true).await {
            Ok(entries) => {
                result.warnings = collision_warnings(&entries);
                true
            }
            Err(_) => false,
        });
        result.commit_id = Some(commit);
        Ok(json!(result))
    }
}

async fn fast_forward(
    objects: &GitObjects<'_>,
    target: &str,
    old: &ObjectId,
    new: &ObjectId,
) -> Result<(), ApiError> {
    let update = RefUpdate {
        name: target.into(),
        expected: RefExpectation::At(old.clone()),
        new: Some(new.clone()),
    };
    let outcomes = objects
        .backend
        .update_refs(objects.repository, &[update])
        .await;
    match outcomes {
        Ok(v) if v.len() == 1 && v[0].name == target => match v[0].rejection {
            None => return Ok(()),
            Some(RefRejection::Stale | RefRejection::AlreadyExists) => {}
            _ => return Err(internal()),
        },
        Ok(_) => return Err(internal()),
        Err(BackendError::StaleExpectation { actual }) => {
            return if actual.as_ref() == Some(new) {
                Ok(())
            } else {
                Err(conflict(target, old, actual))
            };
        }
        Err(e) => return Err(backend_error(e)),
    }
    let actual = objects
        .backend
        .list_refs(objects.repository, &[target.into()])
        .await
        .map_err(backend_error)?
        .refs
        .into_iter()
        .find(|r| r.name == target)
        .map(|r| r.object_id);
    if actual.as_ref() == Some(new) {
        Ok(())
    } else {
        Err(conflict(target, old, actual))
    }
}
