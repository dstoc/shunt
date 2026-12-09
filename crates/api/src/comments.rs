use serde::{Deserialize, Serialize};

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Serialize, Deserialize)]
pub struct CommentRevision {
    pub revision: i64,
    pub timestamp: i64,
    pub body: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Serialize, Deserialize)]
pub struct CommentHistory {
    pub items: Vec<CommentRevision>,
    pub next_after: Option<i64>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Deserialize, Serialize)]
pub struct IntegrationComment {
    pub issue_version: i64,
    pub timestamp: i64,
    pub body: String,
    pub revision: i64,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Deserialize, Serialize)]
pub struct IntegrationCommentPage {
    pub items: Vec<IntegrationComment>,
    pub next_after: Option<i64>,
}
