//! Signature verification precedes decoding and dispatch into backend-neutral policy.

use std::sync::Arc;

use ellinden_backend::{BackendRepositoryId, git_policy::*};
use http::HeaderMap;
use prost::Message as _;

use crate::{
    signature,
    wire::enroute::{common::v1alpha1 as common, hook::v1alpha1 as wire},
};

pub const MAX_HOOK_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum HookError {
    #[error("invalid hook signature")]
    Signature,
    #[error("invalid hook request")]
    InvalidRequest,
    #[error("hook request too large")]
    TooLarge,
    #[error("git policy unavailable")]
    Unavailable,
    #[error("hook key {0} is configured for more than one instance")]
    SharedKey(String),
}

/// The hook keys of one backend instance and the policy that answers its calls
/// (ADR-0026). A call is attributed to the instance whose key signed it.
pub struct HookSigner {
    pub keys: Vec<signature::VerifyingKey>,
    pub policy: Arc<dyn GitPolicy>,
}

pub struct HookAdapter {
    signers: Vec<HookSigner>,
    authority: String,
    path: String,
}

impl HookAdapter {
    /// One signer, as for a single backend instance.
    pub fn new(
        keys: Vec<signature::VerifyingKey>,
        endpoint: &str,
        policy: Arc<dyn GitPolicy>,
    ) -> Result<Self, HookError> {
        Self::with_signers(vec![HookSigner { keys, policy }], endpoint)
    }

    /// Every signer needs a key, and a key ID belongs to exactly one signer,
    /// so a signed call has at most one policy. One signer may list a key
    /// twice, as a rotation list can.
    pub fn with_signers(signers: Vec<HookSigner>, endpoint: &str) -> Result<Self, HookError> {
        if signers.is_empty() || signers.iter().any(|signer| signer.keys.is_empty()) {
            return Err(HookError::InvalidRequest);
        }
        let mut owners = std::collections::HashMap::new();
        for (index, signer) in signers.iter().enumerate() {
            for key in &signer.keys {
                if *owners.entry(key.keyid().to_owned()).or_insert(index) != index {
                    return Err(HookError::SharedKey(key.keyid().to_owned()));
                }
            }
        }
        let url = url::Url::parse(endpoint).map_err(|_| HookError::InvalidRequest)?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(HookError::InvalidRequest);
        }
        let authority = url[url::Position::BeforeHost..url::Position::AfterPort].to_owned();
        Ok(Self {
            signers,
            authority,
            path: url.path().to_owned(),
        })
    }

    /// The HTTP route must supply the actual method, authority, path and body.
    pub async fn handle(
        &self,
        method: &str,
        authority: &str,
        path: &str,
        headers: &HeaderMap,
        body: &[u8],
        now: u64,
    ) -> Result<Vec<u8>, HookError> {
        if body.len() > MAX_HOOK_BYTES {
            return Err(HookError::TooLarge);
        }
        if method != "POST" || authority != self.authority || path != self.path {
            return Err(HookError::Signature);
        }
        let covered = signature::Covered {
            method,
            authority,
            path,
            body,
        };
        // Key IDs are unique across signers, so at most one signer verifies.
        let policy = &self
            .signers
            .iter()
            .find(|signer| signature::verify(&signer.keys, &covered, headers, now).is_ok())
            .ok_or(HookError::Signature)?
            .policy;
        let request = wire::HookRequest::decode(body).map_err(|_| HookError::InvalidRequest)?;
        use wire::{hook_request::Call, hook_response::Answer};
        let answer = match request.call.ok_or(HookError::InvalidRequest)? {
            Call::Authorize(request) => {
                let operation = match wire::Access::try_from(request.access) {
                    Ok(wire::Access::Read) => GitOperation::Read,
                    Ok(wire::Access::Write) => GitOperation::Write,
                    _ => return Err(HookError::InvalidRequest),
                };
                let result = policy
                    .authorize(&GitRequest {
                        path: request.repo_path,
                        operation,
                        headers: request
                            .headers
                            .into_iter()
                            .map(|header| (header.name, header.value.into_bytes()))
                            .collect(),
                    })
                    .await;
                use wire::authorize_response::Outcome;
                let outcome = match result {
                    Ok(grant) if grant.context.len() <= 8192 => Outcome::Granted(wire::Granted {
                        repo: Some(common::RepoKey {
                            key: grant.repository.as_str().to_owned(),
                        }),
                        actor: grant.actor,
                        context: grant.context,
                    }),
                    Ok(_) | Err(GitDenial::Unavailable) => return Err(HookError::Unavailable),
                    Err(denial) => {
                        let denial = match denial {
                            GitDenial::Unauthorized => wire::Denial::Unauthorized,
                            GitDenial::Forbidden => wire::Denial::Forbidden,
                            GitDenial::NotFound => wire::Denial::NotFound,
                            GitDenial::Unavailable => unreachable!(),
                        };
                        Outcome::Denied(wire::Denied {
                            denial: denial as i32,
                            challenge: (denial == wire::Denial::Unauthorized).then(|| {
                                wire::Challenge {
                                    www_authenticate: "Basic realm=\"ellinden\"".into(),
                                    help: "Provide a valid Ellinden token as the password.\n"
                                        .into(),
                                }
                            }),
                        })
                    }
                };
                Answer::Authorize(wire::AuthorizeResponse {
                    outcome: Some(outcome),
                })
            }
            Call::VisibleRefs(request) => {
                let repository = repository(request.repo)?;
                let visible = policy
                    .visible_refs(&request.context, &repository, &request.refnames)
                    .await
                    .map_err(|_| HookError::Unavailable)?;
                if visible.iter().any(|name| !request.refnames.contains(name)) {
                    return Err(HookError::Unavailable);
                }
                Answer::VisibleRefs(wire::VisibleRefsResponse { refnames: visible })
            }
            Call::PreReceive(request) => {
                let repository = repository(request.repo)?;
                let commands = commands(request.commands)?;
                let verdicts = policy
                    .pre_receive(&request.context, &repository, &commands)
                    .await
                    .map_err(|_| HookError::Unavailable)?;
                if verdicts.len() != commands.len() {
                    return Err(HookError::Unavailable);
                }
                let judgements = commands
                    .into_iter()
                    .zip(verdicts)
                    .map(|(command, reason)| wire::RefJudgement {
                        refname: command.name,
                        judgement: if reason.is_some() {
                            wire::Judgement::Refuse
                        } else {
                            wire::Judgement::Allow
                        } as i32,
                        reason: reason.unwrap_or_default(),
                    })
                    .collect();
                Answer::PreReceive(wire::PreReceiveResponse { judgements })
            }
            Call::PostReceive(request) => {
                let repository = repository(request.repo)?;
                policy
                    .post_receive(&request.context, &repository, &commands(request.commands)?)
                    .await
                    .map_err(|_| HookError::Unavailable)?;
                Answer::PostReceive(wire::PostReceiveResponse {
                    messages: Vec::new(),
                })
            }
        };
        Ok(wire::HookResponse {
            answer: Some(answer),
        }
        .encode_to_vec())
    }
}

fn repository(value: Option<common::RepoKey>) -> Result<BackendRepositoryId, HookError> {
    value
        .ok_or(HookError::InvalidRequest)?
        .key
        .try_into()
        .map_err(|_| HookError::InvalidRequest)
}

fn commands(values: Vec<wire::RefCommand>) -> Result<Vec<GitCommand>, HookError> {
    values
        .into_iter()
        .map(|value| {
            Ok(GitCommand {
                name: value.refname,
                old: value
                    .old_object_id
                    .map(|id| id.hex.parse().map_err(|_| HookError::InvalidRequest))
                    .transpose()?,
                new: value
                    .new_object_id
                    .map(|id| id.hex.parse().map_err(|_| HookError::InvalidRequest))
                    .transpose()?,
                force: value.force,
            })
        })
        .collect()
}
