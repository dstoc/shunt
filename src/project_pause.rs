//! Owner project registry and pickup controls.
use serde::{Deserialize, Serialize};
use shunt::routing::ModelEffort;
use uuid::Uuid;

use crate::{client, issue_reference::ConfiguredProject, print_json};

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

#[derive(Deserialize, Serialize, ts_rs::TS)]
pub(crate) struct ProjectRecord {
    pub id: String,
    pub name: String,
    pub default_workflow_id: Uuid,
}

#[derive(Deserialize, Serialize, ts_rs::TS)]
pub(crate) struct ProjectPage {
    pub items: Vec<ProjectRecord>,
    pub next_after: Option<String>,
}

#[derive(Serialize, ts_rs::TS)]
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
    /// List projects in stable ID order.
    List {
        /// Continue after this project ID.
        #[arg(long)]
        after: Option<String>,
    },
    /// Create a project with the observed revision of a shared workflow.
    Create {
        /// New project ID.
        id: String,
        /// Project display name.
        #[arg(long)]
        name: String,
        /// Default workflow UUID.
        #[arg(long)]
        workflow_id: Uuid,
        /// Current revision of that workflow.
        #[arg(long)]
        workflow_revision: u32,
    },
    /// Inspect the selected project's default workflow, pickup, and archive settings.
    Show,
    /// Set the shared workflow used for new issues.
    SetDefaultWorkflow {
        /// New default workflow UUID.
        workflow_id: Uuid,
        /// Default workflow revision from project show.
        #[arg(long)]
        base_revision: i64,
    },
    /// Read allowed model and effort pairs for a project state.
    AgentPairs {
        /// Workflow state UUID.
        state: Uuid,
    },
    /// Replace allowed pairs for a project state at the observed setting revision.
    SetAgentPairs {
        /// Workflow state UUID.
        state: Uuid,
        /// Setting revision returned by project agent-pairs.
        #[arg(long)]
        base_revision: i64,
        /// Allow one model and effort pair. Repeat to allow more pairs.
        #[arg(long = "pair", num_args = 2, value_names = ["MODEL", "EFFORT"],
              required_unless_present = "clear", conflicts_with = "clear")]
        pairs: Vec<String>,
        /// Disable pickup for this state by setting an empty pair list.
        #[arg(long)]
        clear: bool,
    },
    /// Pause agent pickup for the selected project.
    Pause {
        /// Pickup revision from project show.
        #[arg(long)]
        base_revision: i64,
    },
    /// Resume agent pickup for the selected project.
    Resume {
        /// Pickup revision from project show.
        #[arg(long)]
        base_revision: i64,
    },
    /// Archive the selected project after pausing pickup and verified stop.
    Archive {
        /// Archive revision from project show.
        #[arg(long)]
        base_revision: i64,
    },
    /// Restore project writes while keeping pickup paused.
    Unarchive {
        /// Archive revision from project show.
        #[arg(long)]
        base_revision: i64,
    },
}

impl Command {
    pub(crate) fn run(self, endpoint: &str, selector: Option<&str>) -> anyhow::Result<()> {
        let api = client::Api::new(endpoint)?;
        let key = crate::api_key::read()?;
        let project = ConfiguredProject {
            api: &api,
            owner_key: &key,
        };
        let project_id = || project.resolve_owner_project(selector);
        let project_path = |operation: &str| -> anyhow::Result<String> {
            Ok(format!("/v1/projects/{}/{operation}", project_id()?))
        };
        let agent_pairs_path = |state: Uuid| -> anyhow::Result<String> {
            Ok(format!(
                "{PROJECTS}/{}/states/{state}/agent-pairs",
                project_id()?
            ))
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
            Self::Show => api.get(&project_path("pickup")?, &key),
            Self::SetDefaultWorkflow {
                workflow_id,
                base_revision,
            } => {
                let path = project_path("default-workflow")?;
                api.request(reqwest::Method::PUT, &path, &key)
                    .json(&SetDefaultWorkflow {
                        base_revision,
                        workflow_id,
                    })
            }
            Self::AgentPairs { state } => api.get(&agent_pairs_path(state)?, &key),
            Self::SetAgentPairs {
                state,
                base_revision,
                pairs,
                ..
            } => {
                let (pairs, _) = pairs.as_chunks::<2>();
                let pairs: Vec<_> = pairs
                    .iter()
                    .map(|[model, effort]| ModelEffort { model, effort })
                    .collect();
                api.request(reqwest::Method::PUT, &agent_pairs_path(state)?, &key)
                    .json(&serde_json::json!({"base_revision":base_revision,"pairs":pairs}))
            }
            Self::Pause { base_revision } | Self::Resume { base_revision } => api
                .request(reqwest::Method::PUT, &project_path("pickup")?, &key)
                .json(&SetPickup {
                    base_revision,
                    paused: matches!(self, Self::Pause { .. }),
                }),
            Self::Archive { base_revision } | Self::Unarchive { base_revision } => {
                let request = api
                    .request(reqwest::Method::PUT, &project_path("archive")?, &key)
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
