//! HTTP and MCP decode the same strict request shapes.

mod merge;
pub use merge::{MergeBranch, Resolution, Side};

use ellinden_backend::FileMode;
use ellinden_protocol::{
    BranchId, CompactionId, IdentityId, IdentityKind, ObjectId, RepositoryId, Scope, TokenId,
};
use serde::{Deserialize, Serialize};

fn main_branch() -> String {
    "main".into()
}
fn head() -> String {
    "HEAD".into()
}
fn limit() -> u32 {
    100
}
fn yes() -> bool {
    true
}
fn hour() -> u64 {
    3600
}

#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
#[serde(tag = "operation", content = "input", rename_all = "snake_case")]
pub enum Operation {
    CreateRepository(CreateRepository),
    GetRepository(Repository),
    ListRepositories(ListRepositories),
    DeleteRepository(Repository),
    RequestCompaction(Repository),
    GetReclamation(GetReclamation),
    CreateEphemeralBranch(CreateEphemeralBranch),
    GetBranch(Branch),
    ListBranches(ListBranches),
    ExtendBranch(ExtendBranch),
    PromoteBranch(Branch),
    RestoreBranch(Branch),
    WriteChangeset(Box<WriteChangeset>),
    MergeBranch(Box<MergeBranch>),
    ReadFile(ReadFile),
    GetCommitProvenance(CommitProvenance),
    ListCommits(ListCommits),
    ListTree(ListTree),
    Diff(Diff),
    CreateIdentity(CreateIdentity),
    GetIdentity(Identity),
    MintToken(MintToken),
    RevokeToken(Token),
    DisableIdentity(Identity),
}

/// The scope an operation needs. A name that is not listed needs the widest
/// one, so forgetting an operation here refuses it instead of opening it.
pub fn required_scope(name: &str) -> Scope {
    match name {
        "get_repository"
        | "list_repositories"
        | "get_reclamation"
        | "get_branch"
        | "list_branches"
        | "read_file"
        | "get_commit_provenance"
        | "list_commits"
        | "list_tree"
        | "diff"
        // Any token may mint a narrower one for its own identity.
        | "mint_token" => Scope::RepoRead,
        "write_changeset"
        | "merge_branch"
        | "create_ephemeral_branch"
        | "extend_branch"
        | "promote_branch"
        | "restore_branch" => {
            Scope::RepoWrite
        }
        "create_repository" | "delete_repository" | "request_compaction" => Scope::RepoAdmin,
        _ => Scope::TenantAdmin,
    }
}

impl Operation {
    pub fn repository(&self) -> Option<&RepositoryId> {
        match self {
            Self::GetRepository(v) | Self::DeleteRepository(v) | Self::RequestCompaction(v) => {
                Some(&v.repository_id)
            }
            Self::GetReclamation(v) => Some(&v.repository_id),
            Self::CreateEphemeralBranch(v) => Some(&v.repository_id),
            Self::GetBranch(v) | Self::PromoteBranch(v) | Self::RestoreBranch(v) => {
                Some(&v.repository_id)
            }
            Self::ListBranches(v) => Some(&v.repository_id),
            Self::ExtendBranch(v) => Some(&v.repository_id),
            Self::WriteChangeset(v) => Some(&v.repository_id),
            Self::MergeBranch(v) => Some(&v.repository_id),
            Self::ReadFile(v) => Some(&v.repository_id),
            Self::GetCommitProvenance(v) => Some(&v.repository_id),
            Self::ListCommits(v) => Some(&v.repository_id),
            Self::ListTree(v) => Some(&v.repository_id),
            Self::Diff(v) => Some(&v.repository_id),
            _ => None,
        }
    }
    pub fn scope(&self) -> Scope {
        required_scope(self.name())
    }
    fn name(&self) -> &'static str {
        match self {
            Self::CreateRepository(_) => "create_repository",
            Self::GetRepository(_) => "get_repository",
            Self::ListRepositories(_) => "list_repositories",
            Self::DeleteRepository(_) => "delete_repository",
            Self::RequestCompaction(_) => "request_compaction",
            Self::GetReclamation(_) => "get_reclamation",
            Self::CreateEphemeralBranch(_) => "create_ephemeral_branch",
            Self::GetBranch(_) => "get_branch",
            Self::ListBranches(_) => "list_branches",
            Self::ExtendBranch(_) => "extend_branch",
            Self::PromoteBranch(_) => "promote_branch",
            Self::RestoreBranch(_) => "restore_branch",
            Self::WriteChangeset(_) => "write_changeset",
            Self::MergeBranch(_) => "merge_branch",
            Self::ReadFile(_) => "read_file",
            Self::GetCommitProvenance(_) => "get_commit_provenance",
            Self::ListCommits(_) => "list_commits",
            Self::ListTree(_) => "list_tree",
            Self::Diff(_) => "diff",
            Self::CreateIdentity(_) => "create_identity",
            Self::GetIdentity(_) => "get_identity",
            Self::MintToken(_) => "mint_token",
            Self::RevokeToken(_) => "revoke_token",
            Self::DisableIdentity(_) => "disable_identity",
        }
    }
    pub fn mutating(&self) -> bool {
        !matches!(
            self,
            Self::GetRepository(_)
                | Self::ListRepositories(_)
                | Self::ReadFile(_)
                | Self::GetCommitProvenance(_)
                | Self::ListCommits(_)
                | Self::ListTree(_)
                | Self::Diff(_)
                | Self::GetIdentity(_)
                | Self::GetReclamation(_)
                | Self::GetBranch(_)
                | Self::ListBranches(_)
        )
    }
}

#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateRepository {
    pub name: String,
    #[serde(default = "main_branch")]
    pub default_branch: String,
}

#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Repository {
    pub repository_id: RepositoryId,
}

#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListRepositories {
    #[serde(default = "limit")]
    pub limit: u32,
    pub page_token: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(
    tag = "kind",
    content = "object_id",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum ExpectedTip {
    Absent,
    At(ObjectId),
}

#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteChangeset {
    pub repository_id: RepositoryId,
    #[serde(default = "main_branch")]
    pub branch: String,
    pub expected: Option<ExpectedTip>,
    pub message: String,
    pub author: Option<GitIdentity>,
    pub committer: Option<GitIdentity>,
    pub changes: Vec<FileChange>,
    pub provenance: Option<Provenance>,
}

/// Unverified claims about how a change was produced (ADR-0018).
#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Provenance {
    /// The model that produced the change, such as a model ID. Printable ASCII, 1 to 255 characters.
    pub model: Option<String>,
    /// The client's session or run identifier. Printable ASCII, 1 to 255 characters.
    pub session_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CommitProvenance {
    pub repository_id: RepositoryId,
    pub commit_id: ObjectId,
}

#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GitIdentity {
    pub name: String,
    pub email: String,
    #[schemars(extend("format" = "date-time"))]
    pub time: String,
}

#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum FileChange {
    Put {
        path: Option<String>,
        path_b64: Option<String>,
        contents: Option<String>,
        contents_b64: Option<String>,
        mode: Option<FileMode>,
    },
    Delete {
        path: Option<String>,
        path_b64: Option<String>,
    },
    #[schemars(transform = edit_path)]
    Edit {
        #[schemars(with = "String")]
        path: Option<String>,
        #[schemars(with = "String")]
        path_b64: Option<String>,
        #[schemars(length(min = 1))]
        edits: Vec<Edit>,
    },
}

fn edit_path(schema: &mut schemars::Schema) {
    schema.insert("required".into(), serde_json::json!(["action", "edits"]));
    schema.insert(
        "oneOf".into(),
        serde_json::json!([{"required":["path"]},{"required":["path_b64"]}]),
    );
}

fn edit_text(schema: &mut schemars::Schema) {
    schema.remove("required");
    schema.insert(
        "allOf".into(),
        serde_json::json!([
            {"oneOf":[{"required":["old"]},{"required":["old_b64"]}]},
            {"oneOf":[{"required":["new"]},{"required":["new_b64"]}]}
        ]),
    );
}

#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = edit_text)]
pub struct Edit {
    #[schemars(with = "String", length(min = 1))]
    pub old: Option<String>,
    #[schemars(with = "String", length(min = 1))]
    pub old_b64: Option<String>,
    #[schemars(with = "String")]
    pub new: Option<String>,
    #[schemars(with = "String")]
    pub new_b64: Option<String>,
    #[serde(default)]
    pub replace_all: bool,
}

#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadFile {
    pub repository_id: RepositoryId,
    #[serde(default = "head")]
    pub revision: String,
    pub path: Option<String>,
    pub path_b64: Option<String>,
    #[serde(default)]
    pub always_base64: bool,
}

#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = |schema: &mut schemars::Schema| {
    schema.insert("not".into(), serde_json::json!({"required": ["path", "path_b64"]}));
})]
pub struct ListCommits {
    pub repository_id: RepositoryId,
    #[serde(default = "head")]
    pub revision: String,
    pub path: Option<String>,
    pub path_b64: Option<String>,
    #[serde(default = "commit_limit")]
    #[schemars(range(min = 1, max = 100))]
    pub limit: u32,
    pub page_token: Option<String>,
}

fn commit_limit() -> u32 {
    30
}

#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListTree {
    pub repository_id: RepositoryId,
    #[serde(default = "head")]
    pub revision: String,
    #[serde(default = "yes")]
    pub recursive: bool,
    #[serde(default = "limit")]
    pub limit: u32,
    pub page_token: Option<String>,
}

#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Diff {
    pub repository_id: RepositoryId,
    pub from: String,
    pub to: String,
    #[serde(default = "limit")]
    pub limit: u32,
    pub page_token: Option<String>,
}

#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateIdentity {
    #[schemars(with = "PublicIdentityKind")]
    pub kind: IdentityKind,
    pub name: String,
    pub owner_id: Option<IdentityId>,
}

#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub identity_id: IdentityId,
}

#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MintToken {
    pub identity_id: IdentityId,
    pub scope: Scope,
    pub repositories: Option<Vec<RepositoryId>>,
    #[serde(default = "hour")]
    pub ttl_seconds: u64,
}

#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Token {
    pub token_id: TokenId,
}

#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateEphemeralBranch {
    pub repository_id: RepositoryId,
    pub name: String,
    pub start_commit: ObjectId,
    #[serde(default = "hour")]
    pub ttl_seconds: u64,
}

#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Branch {
    pub repository_id: RepositoryId,
    pub branch_id: BranchId,
}

#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExtendBranch {
    pub repository_id: RepositoryId,
    pub branch_id: BranchId,
    pub ttl_seconds: u64,
}

#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListBranches {
    pub repository_id: RepositoryId,
    /// Only live backups of this branch.
    pub backup_of: Option<String>,
    #[serde(default = "limit")]
    pub limit: u32,
    pub page_token: Option<String>,
}

#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetReclamation {
    pub repository_id: RepositoryId,
    pub compaction_id: Option<CompactionId>,
    #[serde(default = "limit")]
    pub limit: u32,
    pub page_token: Option<String>,
}

/// System actors are internal and cannot be created through an operation.
#[derive(schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum PublicIdentityKind {
    Human,
    Agent,
}

#[cfg(test)]
mod tests {
    #[test]
    fn create_identity_schema_only_advertises_public_kinds() {
        let schema = serde_json::to_value(schemars::schema_for!(super::CreateIdentity)).unwrap();
        assert_eq!(
            schema["$defs"]["PublicIdentityKind"]["enum"],
            serde_json::json!(["human", "agent"])
        );
    }
}
