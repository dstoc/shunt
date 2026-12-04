//! Owner interface for the configured project's pickup control.
use serde::{Deserialize, Serialize};

use crate::{client, print_json, secret};

pub(crate) const PATH: &str = "/v1/project/pickup";

#[derive(Serialize)]
pub(crate) struct Pickup {
    pub project_id: String,
    pub default_workflow_id: String,
    pub paused: bool,
    pub revision: i64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetPickup {
    pub base_revision: i64,
    pub paused: bool,
}

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Inspect the configured project's pickup setting.
    Show,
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
