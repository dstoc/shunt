use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use reqwest::Method;
use shunt::protocol::ReplacePolicy;
use std::{fs::File, io::Read, path::PathBuf};

use crate::{api_key, client, print_json};

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Show the current routing policy.
    Show,
    /// Replace the routing policy from a Rego file.
    Set {
        /// Rego policy file.
        file: PathBuf,
        /// Current revision from routing show.
        #[arg(long)]
        base_revision: i64,
    },
}

impl Command {
    pub(crate) fn run(self, endpoint: &str) -> Result<()> {
        let key = api_key::read()?;
        let api = client::Api::new(endpoint)?;
        const PATH: &str = "/v1/policy";
        let request = match self {
            Self::Show => api.get(PATH, &key),
            Self::Set {
                file,
                base_revision,
            } => {
                let limit = shunt_policy::SOURCE_MAX;
                let mut bytes = Vec::new();
                File::open(&file)?
                    .take(limit as u64 + 1)
                    .read_to_end(&mut bytes)?;
                ensure!(bytes.len() <= limit, "routing source exceeds 16 KiB");
                let source = String::from_utf8(bytes).context("routing source is not UTF-8")?;
                api.request(Method::PUT, PATH, &key).json(&ReplacePolicy {
                    base_revision,
                    source,
                })
            }
        };
        // The source is embedded as a JSON string and may contain control escapes.
        print_json(&client::request_bounded(request, 128 * 1024)?)
    }
}
