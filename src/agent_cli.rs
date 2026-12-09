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

#[derive(clap::Args)]
pub(crate) struct ListArgs {
    #[command(flatten)]
    page: PageQuery,
    /// List settled runs on your own runners instead of occupied slots.
    #[arg(long)]
    settled: bool,
}

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// List active agent runs.
    List(ListArgs),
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
            Self::List(ListArgs {
                settled: true,
                page,
            }) => {
                anyhow::ensure!(
                    Kind::of(&key) == Some(Kind::Owner),
                    "--settled requires a direct-user key"
                );
                anyhow::ensure!(
                    page.cursor.as_ref().is_none_or(|c| c.len()
                        == crate::store::agent_controls::SETTLED_CURSOR_LEN
                        && c.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))),
                    "invalid settled agent cursor"
                );
                print_json(&client::request(
                    api.get("/v1/agents/settled", &key).query(&page),
                )?)
            }
            Self::List(ListArgs { page: query, .. }) if integration => {
                let reference = selected_project(project)?;
                let path = project_path(&reference, |id| format!("/v1/projects/{id}/runs"))?;
                print_json(&client::request(api.get(&path, &key).query(&query))?)
            }
            Self::History { run } if integration => {
                let reference = selected_project(project)?;
                let path = project_path(&reference, |id| format!("/v1/projects/{id}/runs/{run}"))?;
                print_json(&client::request(api.get(&path, &key))?)
            }
            Self::List(ListArgs { page: query, .. }) => {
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
