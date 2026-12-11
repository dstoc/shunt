//! Wire records for the qualified integration queue and transitions.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const QUEUE_TITLES_HEADER: &str = "x-shunt-queue-titles";

pub const MAX_REQUIREMENTS: usize = 16;
pub const MAX_QUEUE_SNAPSHOT_BYTES: usize = 256 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TakeClaimAction {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_versions: Vec<Uuid>,
    pub base_version: i64,
    pub workflow_revision: u32,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Serialize, Deserialize)]
pub struct PullRequestEvidence {
    pub version_id: Uuid,
    pub url: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Serialize, Deserialize)]
pub struct QualifiedActorIssue {
    pub issue_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional))]
    pub title: Option<String>,
    pub workflow_revision: u32,
    pub workflow_state: Uuid,
    pub state_entry_version: i64,
    pub version: i64,
}

/// Only a queue snapshot can open a fresh routed queue feed.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum QueueOpening {
    Snapshot(RoutedQueue),
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Deserialize, Serialize)]
pub struct RoutedQueue {
    pub issues: Vec<QualifiedActorIssue>,
}
