use std::{fs::File, io::Read, path::PathBuf};

use anyhow::{Result, ensure};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use shunt::context::{ContextPayload, ContextScope};
use uuid::Uuid;

use crate::{client, print_json, secret};

pub(crate) const ITEMS: &str = "/v1/context/items";
const INPUT_LIMIT: u64 = 2 * 1024 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Item {
    pub scope: ContextScope,
    pub position: i64,
    pub name: String,
    pub payload: ContextPayload,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Put {
    pub base_revision: i64,
    pub item: Item,
}

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// List context item metadata.
    List {
        #[arg(long)]
        cursor: Option<String>,
    },
    /// Read the latest or an exact retained revision.
    Show {
        item: Uuid,
        #[arg(long)]
        revision: Option<i64>,
    },
    /// Create or replace one context item from a JSON file.
    Put {
        item: Uuid,
        #[arg(long)]
        base_revision: i64,
        #[arg(long)]
        file: PathBuf,
    },
    /// Record deletion of a context item at its observed revision.
    Delete {
        item: Uuid,
        #[arg(long)]
        base_revision: i64,
    },
}

impl Command {
    pub fn run(self, server: &str) -> Result<()> {
        let api = client::Api::new(server)?;
        let key = secret("SHUNT_USER_KEY")?;
        let request = match self {
            Self::List { cursor } => {
                let request = api.get(ITEMS, &key);
                match cursor {
                    Some(cursor) => request.query(&[("cursor", cursor)]),
                    None => request,
                }
            }
            Self::Show { item, revision } => {
                let request = api.get(&format!("{ITEMS}/{item}"), &key);
                match revision {
                    Some(revision) => request.query(&[("revision", revision)]),
                    None => request,
                }
            }
            Self::Put {
                item,
                base_revision,
                file,
            } => {
                let mut data = Vec::new();
                File::open(file)?
                    .take(INPUT_LIMIT + 1)
                    .read_to_end(&mut data)?;
                ensure!(
                    data.len() as u64 <= INPUT_LIMIT,
                    "context item file exceeds 2 MiB"
                );
                let data = serde_json::from_slice(&data)
                    .map_err(|_| anyhow::anyhow!("invalid context item file"))?;
                api.request(Method::PUT, &format!("{ITEMS}/{item}"), &key)
                    .json(&Put {
                        base_revision,
                        item: data,
                    })
            }
            Self::Delete {
                item,
                base_revision,
            } => api
                .request(Method::DELETE, &format!("{ITEMS}/{item}"), &key)
                .query(&[("base_revision", base_revision)]),
        };
        print_json(&client::request_bounded(request, INPUT_LIMIT)?)
    }
}
