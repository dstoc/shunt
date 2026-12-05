//! Owner project registry and pickup controls.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{client, issue_reference::ConfiguredProject, print_json, secret};

pub(crate) const PATH: &str = "/v1/project/pickup";
pub(crate) const ARCHIVE_PATH: &str = "/v1/project/archive";
pub(crate) const DEFAULT_WORKFLOW_PATH: &str = "/v1/project/default-workflow";

pub(crate) const PROJECTS: &str = "/v1/projects";
pub(crate) const PROJECT_PAGE_LIMIT: usize = 32;
pub(crate) const PROJECT_BODY_LIMIT: usize = 4096;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateProject {
    pub id: String,
    pub name: String,
    pub workflow_id: Uuid,
    pub workflow_revision: u32,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct ProjectRecord {
    pub id: String,
    pub name: String,
    pub default_workflow_id: Uuid,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct ProjectPage {
    pub items: Vec<ProjectRecord>,
    pub next_after: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct ProjectView {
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

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetPickup {
    pub base_revision: i64,
    pub paused: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetArchive {
    pub base_revision: i64,
    pub archived: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetDefaultWorkflow {
    pub base_revision: i64,
    pub workflow_id: Uuid,
}

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// List owner-visible projects in stable ID order.
    List {
        #[arg(long)]
        after: Option<String>,
    },
    /// Create a project with the observed revision of a shared workflow.
    Create {
        id: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        workflow_id: Uuid,
        #[arg(long)]
        workflow_revision: u32,
    },
    /// Inspect the selected project's default workflow, pickup, and archive settings.
    Show,
    /// Set the shared workflow used for new issues.
    SetDefaultWorkflow {
        workflow_id: Uuid,
        #[arg(long)]
        base_revision: i64,
    },
    /// Pause agent pickup for the selected project.
    Pause {
        #[arg(long)]
        base_revision: i64,
    },
    /// Resume agent pickup for the selected project.
    Resume {
        #[arg(long)]
        base_revision: i64,
    },
    /// Archive the selected project after pausing pickup and verified stop.
    Archive {
        #[arg(long)]
        base_revision: i64,
    },
    /// Restore project writes while keeping pickup paused.
    Unarchive {
        #[arg(long)]
        base_revision: i64,
    },
}

impl Command {
    pub(crate) fn run(self, endpoint: &str, selector: Option<&str>) -> anyhow::Result<()> {
        let api = client::Api::new(endpoint)?;
        let key = secret("SHUNT_USER_KEY")?;
        let project = ConfiguredProject {
            api: &api,
            owner_key: &key,
        };
        let project_id = selector
            .map(|selector| project.resolve_owner_project(selector))
            .transpose()?;
        let project_path = |operation: &str, shorthand: &str| {
            project_id.as_ref().map_or_else(
                || shorthand.to_owned(),
                |id| format!("/v1/projects/{id}/{operation}"),
            )
        };
        let request = match self {
            Self::List { after } => {
                let request = api.get(PROJECTS, &key);
                let request = match after {
                    Some(after) => request.query(&[("after", after)]),
                    None => request,
                };
                return print_json(&client::request_bounded(request, 256 * 1024)?);
            }
            Self::Create {
                id,
                name,
                workflow_id,
                workflow_revision,
            } => {
                let body = CreateProject {
                    id,
                    name,
                    workflow_id,
                    workflow_revision,
                };
                let bytes = serde_json::to_vec(&body)?;
                anyhow::ensure!(
                    bytes.len() <= PROJECT_BODY_LIMIT,
                    "project create exceeds {PROJECT_BODY_LIMIT} bytes"
                );
                api.request(reqwest::Method::POST, PROJECTS, &key)
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(bytes)
            }
            Self::Show => api.get(&project_path("pickup", PATH), &key),
            Self::SetDefaultWorkflow {
                workflow_id,
                base_revision,
            } => {
                let path = project_path("default-workflow", DEFAULT_WORKFLOW_PATH);
                api.request(reqwest::Method::PUT, &path, &key)
                    .json(&SetDefaultWorkflow {
                        base_revision,
                        workflow_id,
                    })
            }
            Self::Pause { base_revision } | Self::Resume { base_revision } => api
                .request(reqwest::Method::PUT, &project_path("pickup", PATH), &key)
                .json(&SetPickup {
                    base_revision,
                    paused: matches!(self, Self::Pause { .. }),
                }),
            Self::Archive { base_revision } | Self::Unarchive { base_revision } => {
                let request = api
                    .request(
                        reqwest::Method::PUT,
                        &project_path("archive", ARCHIVE_PATH),
                        &key,
                    )
                    .json(&SetArchive {
                        base_revision,
                        archived: matches!(self, Self::Archive { .. }),
                    });
                return print_json(&client::request_project_archive(request)?);
            }
        };
        print_json(&client::request(request)?)
    }
}
