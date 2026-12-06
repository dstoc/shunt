use anyhow::Result;
use uuid::Uuid;

use crate::{client, print_json};

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// List active agent runs.
    List,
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
    pub(crate) fn run(self, endpoint: &str) -> Result<()> {
        let api = client::Api::new(endpoint)?;
        match self {
            Self::List => print_json(&client::request(
                api.get("/v1/agents", &crate::api_key::read()?),
            )?),
            Self::History { run } => print_json(&client::request(
                api.get(&format!("/v1/agents/{run}"), &crate::api_key::read()?),
            )?),
            Self::Cancel { run } => {
                client::request(api.post(
                    &format!("/v1/agents/{run}/cancel"),
                    &crate::api_key::read()?,
                    &(),
                ))?;
                Ok(())
            }
        }
    }
}
