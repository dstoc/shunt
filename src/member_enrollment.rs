use std::{
    fs::File,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Create a private key and print its fingerprint.
    Key {
        /// Path to the private key file.
        #[arg(long)]
        key_file: PathBuf,
    },
    /// List membership grants.
    List,
    /// Grant instance access to a key fingerprint.
    Grant {
        /// Member identifier.
        member: String,
        /// Public fingerprint printed by the member.
        #[arg(long)]
        fingerprint: String,
    },
    /// Revoke a membership grant.
    Revoke {
        /// Member identifier.
        member: String,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Grant {
    pub(crate) id: String,
    pub(crate) fingerprint: String,
}

#[derive(Serialize, ts_rs::TS)]
pub(crate) struct Fingerprint {
    fingerprint: String,
}

pub(crate) fn generate(path: &Path) -> Result<()> {
    let key = crate::runner_registration::durable_key_file(
        path,
        crate::api_key::Kind::Owner.prefix(),
        "member",
        File::sync_all,
    )?;
    let fingerprint =
        crate::store::execution_access::fingerprint(&key).context("invalid member key")?;
    let proof = Fingerprint {
        fingerprint: hex::encode(fingerprint),
    };
    crate::print_json(&serde_json::to_vec(&proof)?)
}

impl Command {
    pub(crate) fn run(self, server: &str) -> Result<()> {
        let api = crate::client::Api::new(server)?;
        let key = crate::api_key::read()?;
        let req = match self {
            Self::List => api.get("/v1/members", &key),
            Self::Grant {
                member,
                fingerprint,
            } => api.post(
                "/v1/members",
                &key,
                &Grant {
                    id: member,
                    fingerprint,
                },
            ),
            Self::Revoke { member } => {
                ensure!(
                    !member.is_empty()
                        && member.len() <= 64
                        && member
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                    "invalid member ID"
                );
                api.post(&format!("/v1/members/{member}/revoke"), &key, &())
            }
            Self::Key { .. } => unreachable!("member key generation does not use the network"),
        };
        crate::print_json(&crate::client::request_bounded(req, 64 * 1024)?)
    }
}
