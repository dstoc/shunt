//! Owner controls for the configured runner's pickup setting.
use serde::{Deserialize, Serialize};

use crate::{client, print_json};

pub(crate) const PATH: &str = "/v1/runner/pickup";

#[derive(Serialize, ts_rs::TS)]
pub(crate) struct Pickup {
    pub(crate) paused: bool,
    pub(crate) revision: i64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetPickup {
    pub(crate) base_revision: i64,
    pub(crate) paused: bool,
}

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Register the runner and save its key locally.
    Register {
        /// Name of this runner.
        name: String,
        /// Private file to create or reuse for an exact retry.
        #[arg(long)]
        key_file: std::path::PathBuf,
    },
    /// Show whether runner pickup is paused.
    Show,
    /// Pause new work on the runner.
    Pause {
        /// Revision from runner show.
        #[arg(long)]
        base_revision: i64,
    },
    /// Resume new work on the runner.
    Resume {
        /// Revision from runner show.
        #[arg(long)]
        base_revision: i64,
    },
}

impl Command {
    pub(crate) fn run(self, endpoint: &str) -> anyhow::Result<()> {
        if let Self::Register { name, key_file } = self {
            return crate::runner_registration::register(endpoint, name, &key_file);
        }
        let api = client::Api::new(endpoint)?;
        let key = crate::api_key::read()?;
        let request = match self {
            Self::Register { .. } => unreachable!(),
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
