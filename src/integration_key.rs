//! Owner-only credential lifecycle for named integrations.

use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use std::{
    fs::OpenOptions, io::Write as _, os::unix::fs::OpenOptionsExt, path::PathBuf, str::FromStr,
};
use uuid::Uuid;

pub(crate) const PATH: &str = "/v1/integrations/{actor}/key";

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ActorName(String);

impl ActorName {
    pub(crate) fn parse(value: &str) -> Result<Self, &'static str> {
        if shunt_policy::valid_actor_name(value) {
            Ok(Self(value.to_owned()))
        } else {
            Err("expected 1 to 64 lowercase ASCII letters, digits, underscores, or hyphens")
        }
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for ActorName {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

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
    pub expected: Option<KeyVersion>,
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
    Show {
        /// External actor name.
        actor: ActorName,
    },
    /// Register a credential for an inactive integration.
    Register {
        #[command(flatten)]
        target: KeyOutput,
        #[command(flatten)]
        base: OptionalObserved,
    },
    /// Replace the active credential without changing project grants.
    Rotate {
        #[command(flatten)]
        target: KeyOutput,
        #[command(flatten)]
        base: Observed,
    },
    /// Disable integration access and withdraw its explicit project grant.
    Revoke {
        /// External actor name.
        actor: ActorName,
        #[command(flatten)]
        base: Observed,
    },
}

#[derive(Args)]
pub(crate) struct KeyOutput {
    /// External actor name.
    actor: ActorName,
    /// Write the new bearer to a new private file. Never overwrite a file.
    #[arg(long)]
    key_out: PathBuf,
}

#[derive(Args)]
pub(crate) struct OptionalObserved {
    /// Current generation for an existing integration.
    #[arg(long, requires_all = ["base_state_id", "base_credential_id"])]
    base_generation: Option<i64>,
    /// Current state UUID for an existing integration.
    #[arg(long, requires_all = ["base_generation", "base_credential_id"])]
    base_state_id: Option<Uuid>,
    /// Current credential UUID, or 'none' for a null credential.
    #[arg(long, value_name = "UUID|none", value_parser = credential, requires_all = ["base_generation", "base_state_id"])]
    base_credential_id: Option<String>,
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

impl OptionalObserved {
    fn version(self) -> Option<KeyVersion> {
        Some(
            Observed {
                base_generation: self.base_generation?,
                base_state_id: self.base_state_id?,
                base_credential_id: self.base_credential_id?,
            }
            .into(),
        )
    }
}

impl Command {
    pub(crate) fn run(self, endpoint: &str) -> anyhow::Result<()> {
        let api = crate::client::Api::new(endpoint)?;
        let bearer = crate::api_key::read()?;
        let (actor, operation, expected, output) = match self {
            Self::Show { actor } => {
                let path = PATH.replace("{actor}", actor.as_str());
                let body = crate::client::request_bounded(api.get(&path, &bearer), 4096)?;
                return print_view(&body);
            }
            Self::Register { target, base } => (
                target.actor,
                Operation::Register,
                base.version(),
                Some(target.key_out),
            ),
            Self::Rotate { target, base } => (
                target.actor,
                Operation::Rotate,
                Some(base.into()),
                Some(target.key_out),
            ),
            Self::Revoke { actor, base } => (actor, Operation::Revoke, Some(base.into()), None),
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
        let path = PATH.replace("{actor}", actor.as_str());
        let update = api
            .request(reqwest::Method::PUT, &path, &bearer)
            .json(&Change {
                operation,
                expected,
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
