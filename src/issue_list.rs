use serde::{Deserialize, Serialize};

#[derive(clap::Args, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IssueList {
    /// Find an exact issue number in this instance's project.
    #[arg(long)]
    pub number: Option<i64>,
    /// Find literal text in the task. ASCII letters match without regard to case.
    #[arg(long)]
    pub search: Option<String>,
    /// Filter by exact workflow state ID.
    #[arg(long)]
    pub state: Option<String>,
    /// Filter by the issue's pinned workflow revision.
    #[arg(long)]
    pub workflow_revision: Option<u32>,
    /// Maximum issues returned, from 1 to 32 (default 32).
    #[arg(long)]
    pub limit: Option<usize>,
    /// Continue with the next_cursor returned by an earlier page.
    #[arg(long)]
    pub cursor: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct IssuePage {
    pub items: Vec<IssueSummary>,
    pub next_cursor: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct IssueSummary {
    pub issue_id: String,
    pub number: i64,
    pub task: String,
    pub version: i64,
    pub workflow_revision: u32,
    pub workflow_state: Option<String>,
}
