use serde::{Deserialize, Serialize};

use crate::issue_reference::ConfiguredProject;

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
}

impl Command {
    pub(crate) fn run(self, endpoint: &str, project: Option<&str>) -> anyhow::Result<()> {
        let Self::Export(query) = self;
        let api = crate::client::Api::new(endpoint)?;
        let key = crate::secret("SHUNT_USER_KEY")?;
        let path = match project {
            Some(selector) => {
                let id = ConfiguredProject {
                    api: &api,
                    owner_key: &key,
                }
                .resolve_owner_project(selector)?;
                format!("/v1/projects/{id}/runs/usage")
            }
            None => PATH.into(),
        };
        crate::print_json(&crate::client::request(api.get(&path, &key).query(&query))?)
    }
}
