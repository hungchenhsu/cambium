use super::{Edit, FileMode, ObjectId, Provenance, RepositoryId};
use schemars::{JsonSchema, Schema};
use serde::Deserialize;
use serde_json::json;

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = expectations)]
pub struct MergeBranch {
    pub repository_id: RepositoryId,
    pub source: String,
    /// Defaults to the repository's default branch.
    pub target: Option<String>,
    /// The source_commit_id of the conflicts being resolved. Required with resolutions.
    pub expected_source: Option<ObjectId>,
    /// The target_commit_id of the conflicts being resolved. Required with resolutions.
    pub expected_target: Option<ObjectId>,
    pub message: Option<String>,
    pub provenance: Option<Provenance>,
    /// One per path that was reported as a conflict, including those already sent.
    #[serde(default)]
    pub resolutions: Vec<Resolution>,
    /// Compute without writing or reserving an idempotency key.
    #[serde(default)]
    pub dry_run: bool,
}

fn expectations(schema: &mut Schema) {
    schema.insert(
        "if".into(),
        json!({"required":["resolutions"],"properties":{"resolutions":{"minItems":1}}}),
    );
    schema.insert("then".into(),json!({"required":["expected_source","expected_target"],"properties":{"expected_source":{"type":"string"},"expected_target":{"type":"string"}}}));
}

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Source,
    Target,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Resolution {
    /// Use one side's whole file and mode, or its deletion. Everything the other side
    /// changed in this file is dropped, also outside the conflicts.
    #[schemars(transform = resolution)]
    Take {
        path: Option<String>,
        path_b64: Option<String>,
        side: Side,
    },
    /// Edit the merged file, which already has both sides' other changes and shows each
    /// conflict between `<<<<<<< target`, `=======` and `>>>>>>> source` lines. Replace
    /// every conflict including its marker lines. Only for `content` conflicts.
    #[schemars(transform = resolution)]
    Edit {
        path: Option<String>,
        path_b64: Option<String>,
        #[schemars(length(min = 1))]
        edits: Vec<Edit>,
    },
    /// Write the whole file. The mode defaults to the merged one, and is required if only
    /// one side is a symbolic link.
    #[schemars(transform = resolution)]
    Put {
        path: Option<String>,
        path_b64: Option<String>,
        contents: Option<String>,
        contents_b64: Option<String>,
        mode: Option<FileMode>,
    },
    /// Delete the file or directory.
    #[schemars(transform = resolution)]
    Delete {
        path: Option<String>,
        path_b64: Option<String>,
    },
}

fn resolution(schema: &mut Schema) {
    let mut pairs = Vec::new();
    for key in ["path", "contents"] {
        let Some(props) = schema.get_mut("properties") else {
            continue;
        };
        if props.get(key).is_some() {
            let encoded = format!("{key}_b64");
            props[key] = json!({"type":"string"});
            props[&encoded] = json!({"type":"string","contentEncoding":"base64"});
            pairs.push(json!({"oneOf":[{"required":[key]},{"required":[encoded]}]}));
        }
    }
    schema.insert("allOf".into(), json!(pairs));
}
