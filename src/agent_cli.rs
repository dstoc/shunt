use anyhow::Result;
use uuid::Uuid;

use crate::{
    api_key::{Kind, read},
    client,
    issue_reference::{project_path, selected_project},
    print_json,
};

#[derive(clap::Args, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PageQuery {
    /// Continue a run list using its next_cursor.
    #[arg(long)]
    pub(crate) cursor: Option<String>,
}

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// List active agent runs.
    List(PageQuery),
    /// Inspect an agent run.
    History {
        /// Run UUID.
        run: Uuid,
    },
    /// Cancel an agent run.
    Cancel {
        /// Run UUID.
        run: Uuid,
    },
}

impl Command {
    pub(crate) fn run(self, endpoint: &str, project: Option<&str>) -> Result<()> {
        let api = client::Api::new(endpoint)?;
        let key = read()?;
        let integration = Kind::of(&key) == Some(Kind::Integration);
        match self {
            Self::List(query) if integration => {
                let reference = selected_project(project)?;
                let path = project_path(&reference, |id| format!("/v1/projects/{id}/runs"))?;
                print_json(&client::request(api.get(&path, &key).query(&query))?)
            }
            Self::History { run } if integration => {
                let reference = selected_project(project)?;
                let path = project_path(&reference, |id| format!("/v1/projects/{id}/runs/{run}"))?;
                print_json(&client::request(api.get(&path, &key))?)
            }
            Self::List(query) => {
                anyhow::ensure!(
                    query.cursor.is_none(),
                    "active run list does not accept a cursor"
                );
                print_json(&client::request(api.get("/v1/agents", &key))?)
            }
            Self::History { run } => print_json(&client::request(
                api.get(&format!("/v1/agents/{run}"), &key),
            )?),
            Self::Cancel { run } => {
                client::request(api.post(&format!("/v1/agents/{run}/cancel"), &key, &()))?;
                Ok(())
            }
        }
    }
}
