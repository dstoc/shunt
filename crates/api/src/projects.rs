use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Deserialize, Serialize)]
pub struct ProjectRecord {
    pub id: String,
    pub name: String,
    pub default_workflow_id: Uuid,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Deserialize, Serialize)]
pub struct ProjectPage {
    pub items: Vec<ProjectRecord>,
    pub next_after: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Serialize, Deserialize)]
pub struct ProjectView {
    pub project_id: String,
    pub name: String,
    pub default_workflow_id: String,
    pub default_workflow_revision: i64,
    pub agent_pickup_supported: bool,
    pub paused: bool,
    pub revision: i64,
    pub archived: bool,
    pub archive_revision: i64,
}
