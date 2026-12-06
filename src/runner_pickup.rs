//! Owner controls for registered runners.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{client, print_json};

pub(crate) const PATH: &str = "/v1/runners/{id}/pickup";

fn path(id: Uuid) -> String {
    format!("/v1/runners/{id}/pickup")
}

#[derive(Serialize, ts_rs::TS)]
pub(crate) struct Pickup {
    pub(crate) paused: bool,
    pub(crate) revision: i64,
}

#[derive(Serialize, ts_rs::TS)]
pub(crate) struct PickupStatus {
    pub(crate) paused: bool,
    pub(crate) revision: i64,
    pub(crate) backoff_until: Option<i64>,
}

impl Pickup {
    pub(crate) fn with_backoff(self, backoff_until: Option<i64>) -> PickupStatus {
        PickupStatus {
            paused: self.paused,
            revision: self.revision,
            backoff_until,
        }
    }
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
    /// Replace a runner key and cancel work using the old key.
    RotateKey {
        /// Runner ID.
        runner: Uuid,
        /// Current key generation from runner list.
        #[arg(long)]
        generation: i64,
        /// New private key file; reuse that file to retry.
        #[arg(long)]
        key_file: std::path::PathBuf,
    },
    /// Revoke a runner key and cancel its work.
    RevokeKey {
        /// Runner ID.
        runner: Uuid,
        /// Current key generation from runner list.
        #[arg(long)]
        generation: i64,
    },
    /// List registered runners.
    List,
    /// Read private activity for your runners.
    Activity {
        /// Cursor from the previous page.
        #[arg(long)]
        after: Option<String>,
    },
    /// Show runner pickup and any active cooldown.
    Show {
        /// Runner ID.
        runner: Uuid,
    },
    /// Pause new work on the runner.
    Pause {
        /// Runner ID.
        runner: Uuid,
        /// Revision from runner show.
        #[arg(long)]
        base_revision: i64,
    },
    /// Resume new work on the runner.
    Resume {
        /// Runner ID.
        runner: Uuid,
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
        if matches!(self, Self::RotateKey { .. } | Self::RevokeKey { .. }) {
            anyhow::ensure!(
                crate::api_key::Kind::of(&key) == Some(crate::api_key::Kind::Owner),
                "runner key management requires a direct user key"
            );
        }
        use crate::runner_registration::{RevokeKey, RotateKey, key_file, key_path};
        let request = match self {
            Self::Register { .. } => unreachable!(),
            Self::RotateKey {
                runner,
                generation,
                key_file: path,
            } => api
                .request(reqwest::Method::PUT, &key_path(runner), &key)
                .json(&RotateKey {
                    generation,
                    bearer: key_file(&path, std::fs::File::sync_all)?,
                }),
            Self::RevokeKey { runner, generation } => api
                .request(reqwest::Method::DELETE, &key_path(runner), &key)
                .json(&RevokeKey { generation }),
            Self::Activity { after } => {
                anyhow::ensure!(
                    crate::api_key::Kind::of(&key) == Some(crate::api_key::Kind::Owner),
                    "runner activity requires a direct user key"
                );
                let request = api.get(crate::store::runner_activity::PATH, &key);
                let request = match after {
                    Some(cursor) => request.query(&[("after", cursor)]),
                    None => request,
                };
                return print_json(&client::request_runner_activity(request)?);
            }
            Self::List => api.get(crate::runner_registration::PATH, &key),
            Self::Show { runner } => api.get(&path(runner), &key),
            Self::Pause {
                runner,
                base_revision,
            }
            | Self::Resume {
                runner,
                base_revision,
            } => api
                .request(reqwest::Method::PUT, &path(runner), &key)
                .json(&SetPickup {
                    base_revision,
                    paused: matches!(self, Self::Pause { .. }),
                }),
        };
        print_json(&client::request(request)?)
    }
}
