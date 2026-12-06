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
    /// Manage the named keys on your member account.
    Keys {
        #[command(subcommand)]
        command: KeyCommand,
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

pub(crate) const KEYS_PATH: &str = "/v1/member-keys";
pub(crate) const KEY_PATH: &str = "/v1/member-keys/{name}";

#[derive(Clone)]
pub(crate) struct KeyName(String);

impl KeyName {
    pub(crate) fn new(name: String) -> Result<Self, &'static str> {
        if !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            Ok(Self(name))
        } else {
            Err("use 1 to 64 lowercase letters, digits, or hyphens for a member key name")
        }
    }

    pub(crate) fn into_inner(self) -> String {
        self.0
    }

    fn path(&self) -> String {
        format!("{KEYS_PATH}/{}", self.0)
    }
}

impl std::str::FromStr for KeyName {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s.to_owned())
    }
}

#[derive(clap::Subcommand)]
pub(crate) enum KeyCommand {
    /// List your named keys.
    List,
    /// Add a key and save it locally.
    Add {
        /// Key name.
        name: KeyName,
        /// Private file to create or reuse on retry.
        #[arg(long)]
        key_file: PathBuf,
    },
    /// Replace a named key.
    Rotate {
        /// Key name.
        name: KeyName,
        /// Current generation from the key list.
        #[arg(long)]
        generation: i64,
        /// New private file to create or reuse on retry.
        #[arg(long)]
        key_file: PathBuf,
    },
    /// Revoke a named key.
    Revoke {
        /// Key name.
        name: KeyName,
        /// Current generation from the key list.
        #[arg(long)]
        generation: i64,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Rotate {
    pub(crate) generation: i64,
    pub(crate) fingerprint: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Revoke {
    pub(crate) generation: i64,
}

#[derive(Serialize, ts_rs::TS)]
pub(crate) struct KeyView {
    pub(crate) name: String,
    pub(crate) generation: i64,
    pub(crate) revoked: bool,
    pub(crate) current: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Grant {
    pub(crate) id: String,
    pub(crate) fingerprint: String,
}

#[derive(Deserialize, Serialize, ts_rs::TS)]
#[serde(deny_unknown_fields)]
pub(crate) struct Fingerprint {
    pub(crate) fingerprint: String,
}

fn file_fingerprint(path: &Path) -> Result<String> {
    let key = crate::runner_registration::durable_key_file(
        path,
        crate::api_key::Kind::Owner.prefix(),
        "member",
        File::sync_all,
    )?;
    let fingerprint =
        crate::store::execution_access::fingerprint(&key).context("invalid member key")?;
    Ok(hex::encode(fingerprint))
}

pub(crate) fn generate(path: &Path) -> Result<()> {
    let proof = Fingerprint {
        fingerprint: file_fingerprint(path)?,
    };
    crate::print_json(&serde_json::to_vec(&proof)?)
}

impl KeyCommand {
    fn run(self, api: &crate::client::Api, key: &str) -> Result<()> {
        ensure!(
            crate::api_key::Kind::of(key) == Some(crate::api_key::Kind::Owner),
            "member key management requires a direct user key"
        );
        let req = match self {
            Self::List => api.get(KEYS_PATH, key),
            Self::Add { name, key_file } => api.post(
                &name.path(),
                key,
                &Fingerprint {
                    fingerprint: file_fingerprint(&key_file)?,
                },
            ),
            Self::Rotate {
                name,
                generation,
                key_file,
            } => api
                .request(reqwest::Method::PUT, &name.path(), key)
                .json(&Rotate {
                    generation,
                    fingerprint: file_fingerprint(&key_file)?,
                }),
            Self::Revoke { name, generation } => api
                .request(reqwest::Method::DELETE, &name.path(), key)
                .json(&Revoke { generation }),
        };
        crate::print_json(&crate::client::request_bounded(req, 64 * 1024)?)
    }
}

impl Command {
    pub(crate) fn run(self, server: &str) -> Result<()> {
        let api = crate::client::Api::new(server)?;
        let key = crate::api_key::read()?;
        let req = match self {
            Self::Keys { command } => return command.run(&api, &key),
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
