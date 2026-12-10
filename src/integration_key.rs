//! Owner-only credential lifecycle for named integrations.

use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use std::{
    fmt, fs::OpenOptions, io::Write as _, os::unix::fs::OpenOptionsExt, path::PathBuf, str::FromStr,
};
use uuid::Uuid;

pub(crate) const PATH: &str = "/v1/integrations/{actor}/key";
pub(crate) const COLLECTION: &str = "/v1/integrations";
pub(crate) const PAGE_LIMIT: usize = 32;

#[derive(Serialize, ts_rs::TS)]
pub(crate) struct IntegrationSummary {
    pub actor: String,
    pub integration_id: Uuid,
    pub key_active: bool,
}

#[derive(Serialize, ts_rs::TS)]
pub(crate) struct IntegrationPage {
    pub items: Vec<IntegrationSummary>,
    pub next_after: Option<String>,
}

pub(crate) fn list(
    api: &crate::client::Api,
    key: &str,
    after: Option<ActorName>,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        crate::api_key::Kind::of(key) == Some(crate::api_key::Kind::Owner),
        "integration list requires an instance owner key"
    );
    let mut request = api.get(COLLECTION, key);
    if let Some(after) = after {
        request = request.query(&[("after", after.as_str())]);
    }
    crate::print_json(&crate::client::request_bounded(request, 8192)?)
}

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

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "String", into = "String")]
pub(crate) struct KeyVersion {
    pub generation: i64,
    pub state_id: Uuid,
    pub credential_id: Option<Uuid>,
}

impl fmt::Display for KeyVersion {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "key-v1.{}.{}.", self.state_id, self.generation)?;
        match self.credential_id {
            Some(id) => write!(out, "{id}"),
            None => out.write_str("-"),
        }
    }
}

impl FromStr for KeyVersion {
    type Err = &'static str;

    fn from_str(encoded: &str) -> Result<Self, Self::Err> {
        const INVALID: &str = "invalid key version; copy the version from integration key show";
        if encoded.len() > 100 {
            return Err(INVALID);
        }
        let mut parts = encoded.split('.');
        let (Some("key-v1"), Some(state_id), Some(generation), Some(credential_id), None) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            return Err(INVALID);
        };
        let version = Self {
            state_id: state_id.parse().map_err(|_| INVALID)?,
            generation: generation.parse().map_err(|_| INVALID)?,
            credential_id: if credential_id == "-" {
                None
            } else {
                Some(credential_id.parse().map_err(|_| INVALID)?)
            },
        };
        if version.generation <= 0 || version.to_string() != encoded {
            return Err(INVALID);
        }
        Ok(version)
    }
}

impl TryFrom<String> for KeyVersion {
    type Error = &'static str;

    fn try_from(encoded: String) -> Result<Self, Self::Error> {
        encoded.parse()
    }
}

impl From<KeyVersion> for String {
    fn from(version: KeyVersion) -> Self {
        version.to_string()
    }
}

#[derive(Clone, Copy, Deserialize, Serialize, ts_rs::TS)]
pub(crate) struct KeyView {
    pub integration_id: Uuid,
    pub credential_id: Option<Uuid>,
    #[ts(type = "string")]
    pub version: KeyVersion,
}

impl KeyView {
    pub(crate) fn new(integration_id: Uuid, version: KeyVersion) -> Self {
        Self {
            integration_id,
            credential_id: version.credential_id,
            version,
        }
    }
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
        /// Version token from integration key show, if the integration already exists.
        #[arg(long)]
        base_version: Option<KeyVersion>,
    },
    /// Replace the active credential without changing project grants.
    Rotate {
        #[command(flatten)]
        target: KeyOutput,
        /// Version token from integration key show.
        #[arg(long)]
        base_version: KeyVersion,
    },
    /// Disable integration access and withdraw its explicit project grant.
    Revoke {
        /// External actor name.
        actor: ActorName,
        /// Version token from integration key show.
        #[arg(long)]
        base_version: KeyVersion,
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
            Self::Register {
                target,
                base_version,
            } => (
                target.actor,
                Operation::Register,
                base_version,
                Some(target.key_out),
            ),
            Self::Rotate {
                target,
                base_version,
            } => (
                target.actor,
                Operation::Rotate,
                Some(base_version),
                Some(target.key_out),
            ),
            Self::Revoke {
                actor,
                base_version,
            } => (actor, Operation::Revoke, Some(base_version), None),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_version_round_trips_active_and_inactive_observations() {
        let state_id = Uuid::new_v4();
        for credential_id in [None, Some(Uuid::new_v4())] {
            let version = KeyVersion {
                generation: i64::MAX,
                state_id,
                credential_id,
            };
            let token = version.to_string();
            assert_eq!(token.parse(), Ok(version));
            let wire = serde_json::to_value(version).unwrap();
            assert_eq!(wire, token);
            assert_eq!(serde_json::from_value::<KeyVersion>(wire).unwrap(), version);
        }
        for token in [
            format!("key-v1.{state_id}.0.-"),
            format!("key-v1.{state_id}.01.-"),
            format!("key-v1.{state_id}.1.-.extra"),
            format!("v1.{state_id}.0.-"),
        ] {
            assert!(token.parse::<KeyVersion>().is_err());
        }
        assert!(
            serde_json::from_value::<KeyVersion>(serde_json::json!({
                "generation": 1, "state_id": state_id, "credential_id": null
            }))
            .is_err()
        );
    }
}
