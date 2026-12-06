//! Owner-only lifecycle for the configured integration credential.

use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use std::{fs::OpenOptions, io::Write as _, os::unix::fs::OpenOptionsExt, path::PathBuf};
use uuid::Uuid;

pub(crate) const PATH: &str = "/v1/integration/key";

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, ts_rs::TS)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeyVersion {
    pub generation: i64,
    pub state_id: Uuid,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub credential_id: Option<Uuid>,
}

#[derive(Clone, Copy, Deserialize, Serialize, ts_rs::TS)]
pub(crate) struct KeyView {
    pub integration_id: Uuid,
    pub version: KeyVersion,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Operation {
    Register,
    Rotate,
    Revoke,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Change {
    pub expected: KeyVersion,
    pub operation: Operation,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Provisioned {
    #[serde(flatten)]
    pub view: KeyView,
    pub bearer: String,
}

#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum Mutation {
    Provisioned(Provisioned),
    Status(KeyView),
}

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Show integration identity and its current credential version.
    Show,
    /// Register a credential for an inactive integration.
    Register(Issue),
    /// Replace the active credential without changing project grants.
    Rotate(Issue),
    /// Disable integration access and withdraw its explicit project grant.
    Revoke(Observed),
}

#[derive(Args)]
pub(crate) struct Issue {
    #[command(flatten)]
    base: Observed,
    /// Write the new bearer to a new private file. Never overwrite a file.
    #[arg(long)]
    key_out: PathBuf,
}

#[derive(Args)]
pub(crate) struct Observed {
    /// Generation returned by integration key show.
    #[arg(long)]
    base_generation: i64,
    /// Opaque state UUID from integration key show.
    #[arg(long)]
    base_state_id: Uuid,
    /// Credential UUID, or 'none' for a null credential.
    #[arg(long, value_name = "UUID|none", value_parser = credential)]
    base_credential_id: String,
}

fn credential(value: &str) -> Result<String, String> {
    if value == "none" || Uuid::parse_str(value).is_ok() {
        Ok(value.into())
    } else {
        Err("expected a credential UUID or none".into())
    }
}

impl From<Observed> for KeyVersion {
    fn from(value: Observed) -> Self {
        Self {
            generation: value.base_generation,
            state_id: value.base_state_id,
            credential_id: Uuid::parse_str(&value.base_credential_id).ok(),
        }
    }
}

impl Command {
    pub(crate) fn run(self, endpoint: &str) -> anyhow::Result<()> {
        let api = crate::client::Api::new(endpoint)?;
        let bearer = crate::api_key::read()?;
        let (operation, base, output) = match self {
            Self::Show => {
                let body = crate::client::request_bounded(api.get(PATH, &bearer), 4096)?;
                return print_view(&body);
            }
            Self::Register(args) => (Operation::Register, args.base, Some(args.key_out)),
            Self::Rotate(args) => (Operation::Rotate, args.base, Some(args.key_out)),
            Self::Revoke(base) => (Operation::Revoke, base, None),
        };
        // Refuse an existing path before changing the credential. The opened fd
        // keeps the secret private even if somebody replaces the pathname.
        let mut file = output
            .as_ref()
            .map(|path| {
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(path)
            })
            .transpose()?;
        let update = api
            .request(reqwest::Method::PUT, PATH, &bearer)
            .json(&Change {
                operation,
                expected: base.into(),
            });
        let bytes = crate::client::request_bounded(update, 4096)?;
        if let Some(file) = &mut file {
            // Never include a decode error that could echo a server response.
            let result: Provisioned = serde_json::from_slice(&bytes).map_err(|_| {
                anyhow::anyhow!(
                    "invalid integration credential response; inspect before rotating again"
                )
            })?;
            anyhow::ensure!(
                crate::api_key::Kind::of(&result.bearer) == Some(crate::api_key::Kind::Integration),
                "invalid integration credential response; inspect before rotating again"
            );
            writeln!(file, "{}", result.bearer)?;
            file.sync_all()?;
            crate::print_json(&serde_json::to_vec(&result.view)?)
        } else {
            print_view(&bytes)
        }
    }
}

fn print_view(bytes: &[u8]) -> anyhow::Result<()> {
    let view: KeyView = serde_json::from_slice(bytes)
        .map_err(|_| anyhow::anyhow!("invalid integration key status response"))?;
    crate::print_json(&serde_json::to_vec(&view)?)
}
