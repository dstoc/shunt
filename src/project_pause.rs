//! Owner interface for the configured project.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{client, print_json, secret};

pub(crate) const PATH: &str = "/v1/project/pickup";
pub(crate) const DEFAULT_WORKFLOW_PATH: &str = "/v1/project/default-workflow";

#[derive(Serialize)]
pub(crate) struct ProjectView {
    pub project_id: String,
    pub name: String,
    pub default_workflow_id: String,
    pub default_workflow_revision: i64,
    pub paused: bool,
    pub revision: i64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetPickup {
    pub base_revision: i64,
    pub paused: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetDefaultWorkflow {
    pub base_revision: i64,
    pub workflow_id: Uuid,
}

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Inspect the configured project's default workflow and pickup setting.
    Show,
    /// Set the shared workflow used for new issues.
    SetDefaultWorkflow {
        workflow_id: Uuid,
        #[arg(long)]
        base_revision: i64,
    },
    /// Pause fresh agent work in the configured project.
    Pause {
        #[arg(long)]
        base_revision: i64,
    },
    /// Resume fresh agent work in the configured project.
    Resume {
        #[arg(long)]
        base_revision: i64,
    },
}

impl Command {
    pub(crate) fn run(self, endpoint: &str) -> anyhow::Result<()> {
        let api = client::Api::new(endpoint)?;
        let key = secret("SHUNT_USER_KEY")?;
        let request = match self {
            Self::Show => api.get(PATH, &key),
            Self::SetDefaultWorkflow {
                workflow_id,
                base_revision,
            } => api
                .request(reqwest::Method::PUT, DEFAULT_WORKFLOW_PATH, &key)
                .json(&SetDefaultWorkflow {
                    base_revision,
                    workflow_id,
                }),
            Self::Pause { base_revision } | Self::Resume { base_revision } => api
                .request(reqwest::Method::PUT, PATH, &key)
                .json(&SetPickup {
                    base_revision,
                    paused: matches!(self, Self::Pause { .. }),
                }),
        };
        print_json(&client::request(request)?)
    }
}
