use super::{Contents, JsonSchema, ObjectId, Path, Serialize, Warning, warning_items};

#[derive(Serialize, JsonSchema, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MergeStatus {
    UpToDate,
    FastForward,
    Squashed,
    Conflicts,
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ConflictKind {
    Content,
    Binary,
    TooLarge,
    AddedByBoth,
    ModifiedAndDeleted,
    Type,
    DirectoryAndFile,
    Submodule,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct MergeConflict {
    #[serde(flatten)]
    pub path: Path,
    pub kind: ConflictKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "ObjectId")]
    pub base_blob_id: Option<ObjectId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "ObjectId")]
    pub target_blob_id: Option<ObjectId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "ObjectId")]
    pub source_blob_id: Option<ObjectId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Vec<Contents>")]
    pub hunks: Option<Vec<Contents>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "bool")]
    pub hunks_truncated: Option<bool>,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct MergeBody {
    pub status: MergeStatus,
    pub source_commit_id: ObjectId,
    pub target_commit_id: ObjectId,
    pub merge_base_id: ObjectId,
    /// The target after the operation. Omitted for dry runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "ObjectId")]
    pub commit_id: Option<ObjectId>,
    #[schemars(with = "u64")]
    pub conflict_count: usize,
    #[schemars(length(max = 100))]
    pub conflicts: Vec<MergeConflict>,
    #[schemars(length(max = 100))]
    pub line_merged: Vec<Path>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "bool")]
    pub provenance_recorded: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "bool")]
    pub path_collision_check_complete: Option<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(schema_with = "warning_items")]
    pub warnings: Vec<Warning>,
}
