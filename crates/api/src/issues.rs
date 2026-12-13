//! Qualified project issue list, integration detail, and comment contracts.
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeSet;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum IssueStatus {
    Quarantined,
    Terminal,
    Backlog,
    Claimed,
    Blocked,
    Parked,
    Ready,
}

pub const MAX_PAGE: usize = 32;
pub const MAX_COMMENT_BYTES: usize = 4096;
pub const WORKFLOW_CANDIDATE_LIMIT: usize = 8;

/// Only candidate workflow IDs visible to the caller in the selected scope.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AmbiguousWorkflow {
    pub workflow_candidates: Vec<Uuid>,
}

/// Query parameters accepted by the qualified issue collection. A client can send
/// just the subset it supports; omitted options keep the server defaults.
#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IssueList {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub claimed: bool,
    /// Direct members only: show undecided agent-created issues.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending_proposals: bool,
    pub number: Option<i64>,
    pub search: Option<String>,
    pub state: Option<String>,
    pub workflow: Option<String>,
    pub effective_status: Option<IssueStatus>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub include_duplicates: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub include_terminal: bool,
    pub workflow_revision: Option<u32>,
    pub limit: Option<usize>,
    pub cursor: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub struct IssuePage {
    pub items: Vec<IssueSummary>,
    pub next_cursor: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub struct IssueSummary {
    pub issue_id: String,
    pub number: i64,
    pub title: String,
    pub version: i64,
    pub workflow_id: String,
    pub workflow_name: Option<String>,
    pub workflow_state_name: Option<String>,
    pub workflow_state_kind: Option<String>,
    pub effective_status: Option<IssueStatus>,
    pub workflow_revision: u32,
    pub workflow_state: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub struct BlockerRef {
    pub issue_id: String,
    pub canonical_issue_id: String,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub struct Blocker {
    pub kind: String,
    pub origin: String,
    pub issue_id: String,
    pub canonical_issue_id: String,
    pub complete: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    #[serde(default)]
    #[cfg_attr(feature="typescript",ts(optional = nullable, type = "true"))]
    pub withdrawn: bool,
}

impl Blocker {
    pub fn holds(&self) -> bool {
        !self.complete && !self.withdrawn
    }
}

#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub struct IntegrationIssueView {
    pub issue_id: Uuid,
    pub project_id: String,
    pub number: i64,
    pub title: String,
    pub description: Option<String>,
    pub version: i64,
    pub workflow_id: String,
    pub workflow_name: Option<String>,
    pub effective_status: Option<IssueStatus>,
    pub workflow_revision: i64,
    pub workflow_state: Option<String>,
    pub workflow_state_name: Option<String>,
    pub workflow_state_kind: Option<String>,
    pub state_entry_version: Option<i64>,
    pub proposal_status: Option<String>,
    pub manually_parked: bool,
    pub labels: Vec<String>,
    pub duplicate_of: Option<String>,
    pub parent: Option<String>,
    #[serde(default)]
    pub children: Vec<String>,
    #[serde(default)]
    pub children_truncated: bool,
    #[serde(default)]
    pub blockers: Vec<Blocker>,
    #[serde(default)]
    pub blockers_truncated: bool,
    pub blocked_by: Vec<BlockerRef>,
    pub blocked_by_truncated: bool,
    pub blocks: Vec<String>,
    pub blocks_truncated: bool,
}

/// The shared request body; the project and issue are path operands, not fields.
/// Omit the base version to append against the current issue. The HTTP-only
/// legacy flag, if present, must agree with whether a base version was supplied.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AppendComment {
    pub body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_version: Option<i64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "provided_bool"
    )]
    pub blind: Option<bool>,
    pub request_id: Uuid,
}

// An explicit null is not a boolean on the legacy wire.
fn provided_bool<'de, D: Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    bool::deserialize(d).map(Some)
}

pub fn validate_comment_body(body: &str) -> Result<(), &'static str> {
    if body.len() > MAX_COMMENT_BYTES || body.contains('\0') || body.trim().is_empty() {
        return Err("expected nonblank comment text of at most 4096 bytes without NUL");
    }
    Ok(())
}

#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub struct CommentReceipt {
    pub issue_version: i64,
    pub sequence: i64,
}

/// Maximum UTF-8 bytes in an issue description.
pub const ISSUE_DESCRIPTION_LIMIT: usize = 8192;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateIssue<T: Ord = Uuid, W = Uuid> {
    pub request_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workflow_id: Option<W>,
    pub title: String,
    pub description: Option<String>,
    #[serde(default)]
    pub blocked_by: BTreeSet<T>,
    #[serde(default)]
    pub blocks: BTreeSet<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<T>,
    pub duplicate_of: Option<T>,
}

#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub struct Created {
    pub issue_id: Uuid,
}

const MAX_LABEL_BYTES: usize = 64;

pub fn valid_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= MAX_LABEL_BYTES
        && label.trim() == label
        && !label.chars().any(char::is_control)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LabelChange {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_version: Option<i64>,
    pub label: String,
    pub operation: LabelOperation,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LabelOperation {
    Add,
    Remove,
}

#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub struct LabelChangeReceipt {
    pub version: i64,
    pub changed: bool,
}

pub const ISSUE_TITLE_LIMIT: usize = 8192;
pub fn valid_title(title: &str) -> bool {
    !title.trim().is_empty() && title.len() <= ISSUE_TITLE_LIMIT
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditIssue {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_version: Option<i64>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChangeRelation<T = Uuid> {
    Add { target: T },
    Move { from: T, to: T },
    Remove { target: T },
}

impl<T> ChangeRelation<T> {
    pub fn try_map<U, E>(
        self,
        mut resolve: impl FnMut(T) -> Result<U, E>,
    ) -> Result<ChangeRelation<U>, E> {
        Ok(match self {
            Self::Add { target } => ChangeRelation::Add {
                target: resolve(target)?,
            },
            Self::Move { from, to } => ChangeRelation::Move {
                from: resolve(from)?,
                to: resolve(to)?,
            },
            Self::Remove { target } => ChangeRelation::Remove {
                target: resolve(target)?,
            },
        })
    }
}

/// Original public name for the duplicate endpoint.
pub type ChangeDuplicate<T = Uuid> = ChangeRelation<T>;

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDecision {
    Approve,
    Reject,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub base_version: i64,
    pub decision: ReviewDecision,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueVersion {
    pub base_version: i64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectMove<S = Uuid, W = Uuid> {
    pub state: S,
    pub base_version: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_id: Option<W>,
}
