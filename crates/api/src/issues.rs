//! Qualified project issue list, integration detail, and comment contracts.
use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

pub const MAX_PAGE: usize = 32;
pub const MAX_COMMENT_BYTES: usize = 4096;

/// Query parameters accepted by the qualified issue collection. A client can send
/// just the subset it supports; omitted options keep the server defaults.
#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IssueList {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub claimed: bool,
    pub number: Option<i64>,
    pub search: Option<String>,
    pub state: Option<String>,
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
    pub workflow_revision: u32,
    pub workflow_state: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub struct BlockerRef {
    pub issue_id: String,
    pub canonical_issue_id: String,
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
    pub workflow_revision: i64,
    pub workflow_state: Option<String>,
    pub workflow_state_name: Option<String>,
    pub workflow_state_kind: Option<String>,
    pub state_entry_version: Option<i64>,
    pub proposal_status: Option<String>,
    pub manually_parked: bool,
    pub labels: Vec<String>,
    pub duplicate_of: Option<String>,
    pub blocked_by: Vec<BlockerRef>,
    pub blocked_by_truncated: bool,
    pub blocks: Vec<String>,
    pub blocks_truncated: bool,
}

/// The shared request body; the project and issue are path operands, not fields.
/// Some clients explicitly send `blind: false`; versioned clients may omit it.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AppendComment {
    pub body: String,
    pub base_version: Option<i64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "provided_bool"
    )]
    pub blind: Option<bool>,
    pub request_id: Uuid,
}

// Absence means false, but an explicit null is not a boolean on the wire.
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
