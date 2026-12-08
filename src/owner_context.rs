use std::{fs::File, io::Read, path::PathBuf};

use anyhow::{Result, ensure};
use reqwest::{Method, header::CONTENT_TYPE};
use serde::{Deserialize, Serialize};
use shunt::context::{ContextPayload, ContextScope, SKILL_MAX_TOTAL_BYTES};
use uuid::Uuid;

use crate::{
    client,
    issue_reference::{project_path, selected_project},
    print_json,
};

pub(crate) const ITEMS: &str = "/v1/context/items";
pub(crate) const SHARED_ITEMS: &str = "/v1/context/shared/items";
// JSON can encode one decoded byte as six bytes. The skill limit includes
// paths and contents. The remaining 32 KiB covers bounded metadata, the
// request envelope, and at most 16 file objects. Other context kinds are smaller.
pub(crate) const PUT_LIMIT: usize = 6 * SKILL_MAX_TOTAL_BYTES + 32 * 1024;
const FILE_LIMIT: u64 = 2 * 1024 * 1024;
const RESPONSE_LIMIT: u64 = 2 * 1024 * 1024;

#[derive(Deserialize, Serialize, ts_rs::TS)]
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
    /// List metadata for up to 32 context items per page.
    List {
        /// Pass next_cursor unchanged to continue the same snapshot in the same project.
        #[arg(long)]
        cursor: Option<String>,
        /// List only shared instance context.
        #[arg(long)]
        shared: bool,
    },
    /// Read the latest or an exact retained revision.
    Show {
        /// Context item UUID from context list.
        item: Uuid,
        /// Exact retained revision to read. Defaults to the latest revision.
        #[arg(long)]
        revision: Option<i64>,
        /// Read only shared instance context.
        #[arg(long)]
        shared: bool,
    },
    /// Create or replace one context item from a JSON file.
    Put {
        /// New or existing context item UUID.
        item: Uuid,
        /// Current item revision, or 0 for a new item.
        #[arg(long)]
        base_revision: i64,
        /// JSON context item file.
        #[arg(long)]
        file: PathBuf,
    },
    /// Delete a context item.
    Delete {
        /// Context item UUID.
        item: Uuid,
        /// Current context item revision.
        #[arg(long)]
        base_revision: i64,
    },
}

impl Command {
    pub fn run(self, server: &str, project: Option<&str>, instance_selected: bool) -> Result<()> {
        use crate::api_key::Kind;

        let api = client::Api::new(server)?;
        let key = crate::api_key::read()?;
        let shared = matches!(
            &self,
            Self::List { shared: true, .. } | Self::Show { shared: true, .. }
        );
        let items = if shared {
            ensure!(instance_selected, "shared context requires --instance");
            ensure!(project.is_none(), "--shared does not accept --project");
            ensure!(
                matches!(Kind::of(&key), Some(Kind::Owner | Kind::Integration)),
                "shared context is not available with these credentials"
            );
            SHARED_ITEMS.to_owned()
        } else {
            let reference = selected_project(project)?;
            project_path(&reference, |id| format!("/v1/projects/{id}/context/items"))?
        };
        let request = match self {
            Self::List { cursor, .. } => {
                let request = api.get(&items, &key);
                match cursor {
                    Some(cursor) => request.query(&[("cursor", cursor)]),
                    None => request,
                }
            }
            Self::Show { item, revision, .. } => {
                let request = api.get(&format!("{items}/{item}"), &key);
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
                    .take(FILE_LIMIT + 1)
                    .read_to_end(&mut data)?;
                ensure!(
                    data.len() as u64 <= FILE_LIMIT,
                    "context item file exceeds 2 MiB"
                );
                let data = serde_json::from_slice(&data)
                    .map_err(|_| anyhow::anyhow!("invalid context item file"))?;
                let body = serde_json::to_vec(&Put {
                    base_revision,
                    item: data,
                })?;
                ensure!(
                    body.len() <= PUT_LIMIT,
                    "encoded context request exceeds {PUT_LIMIT} bytes"
                );
                api.request(Method::PUT, &format!("{items}/{item}"), &key)
                    .header(CONTENT_TYPE, "application/json")
                    .body(body)
            }
            Self::Delete {
                item,
                base_revision,
            } => api
                .request(Method::DELETE, &format!("{items}/{item}"), &key)
                .query(&[("base_revision", base_revision)]),
        };
        print_json(&client::request_bounded(request, RESPONSE_LIMIT)?)
    }
}
