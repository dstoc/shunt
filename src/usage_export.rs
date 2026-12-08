use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::issue_reference::{project_path, selected_project};

#[derive(clap::Args, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExportUsage {
    /// Include settlements at or after this Unix timestamp in seconds.
    #[arg(long)]
    pub since: i64,
    /// Include settlements before this Unix timestamp in seconds.
    #[arg(long)]
    pub until: i64,
    /// Continue the same project and time window using its next_cursor.
    #[arg(long)]
    pub cursor: Option<String>,
}

pub(crate) const PATH: &str = "/v1/runs/usage";

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Export recorded usage from settled attempts in this project.
    Export(ExportUsage),
    /// Show numeric usage for a settled run.
    Show {
        /// Run UUID.
        run: Uuid,
    },
}

impl Command {
    pub(crate) fn run(self, endpoint: &str, project: Option<&str>) -> anyhow::Result<()> {
        let api = crate::client::Api::new(endpoint)?;
        let key = crate::api_key::read()?;
        let reference = selected_project(project)?;
        let request = match self {
            Self::Export(query) => {
                let path = project_path(&reference, |id| format!("/v1/projects/{id}/runs/usage"))?;
                api.get(&path, &key).query(&query)
            }
            Self::Show { run } => {
                anyhow::ensure!(
                    crate::api_key::Kind::of(&key) == Some(crate::api_key::Kind::Integration),
                    "use issue usage to inspect usage on your runner"
                );
                let path = project_path(&reference, |id| {
                    format!("/v1/projects/{id}/runs/{run}/usage")
                })?;
                api.get(&path, &key)
            }
        };
        crate::print_json(&crate::client::request(request)?)
    }
}
