//! Instance configuration wire types. Store validation and permissions remain in Shunt.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const MAX_DEFINITION_BYTES: usize = 64 * 1024;
pub const MAX_STATES: usize = 64;
pub const MAX_TRANSITIONS: usize = 256;

// A startup file can spell UUIDs without hyphens and use a one-digit revision.
// Budget the extra bytes needed by its compact, canonical editor response.
pub const MAX_WORKFLOW_EDIT_BYTES: usize =
    MAX_DEFINITION_BYTES + 4 * (2 + MAX_STATES + 3 * MAX_TRANSITIONS) + 9;

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowSummary {
    pub id: Uuid,
    pub name: String,
    pub revision: u32,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowPage {
    pub items: Vec<WorkflowSummary>,
    pub next_after: Option<Uuid>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowDefinition {
    pub id: Uuid,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub description: Option<String>,
    #[serde(default)]
    pub revision: u32,
    pub initial_state_id: Uuid,
    pub states: Vec<State>,
    pub transitions: Vec<Transition>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    pub id: Uuid,
    pub name: String,
    pub position: u32,
    pub category: StateCategory,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StateCategory {
    Backlog,
    Active,
    Terminal,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Transition {
    pub id: Uuid,
    pub action: String,
    pub source_state_id: Uuid,
    pub destination_state_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub actors: Option<Vec<ActionActor>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requirements: Vec<ArtifactRequirement>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ActionActor {
    User,
    Agent,
    External { name: String },
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactRequirement {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub kind: Option<ArtifactKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub content_type_prefix: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    Text,
    Link,
    PullRequest,
    File,
    Folder,
}

impl ArtifactKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Link => "link",
            Self::PullRequest => "pull_request",
            Self::File => "file",
            Self::Folder => "folder",
        }
    }
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "text" => Some(Self::Text),
            "link" => Some(Self::Link),
            "pull_request" => Some(Self::PullRequest),
            "file" => Some(Self::File),
            "folder" => Some(Self::Folder),
            _ => None,
        }
    }
    pub const fn is_blob(self) -> bool {
        !matches!(self, Self::Folder)
    }
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    pub revision: i64,
    pub source: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplacePolicy {
    pub base_revision: i64,
    pub source: String,
}
