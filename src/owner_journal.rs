use std::{fs::File, io::Read, path::PathBuf};

use anyhow::{Result, ensure};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use shunt::context::{JOURNAL_BODY_LIMIT, JOURNAL_ENTRY_LIMIT};
use uuid::Uuid;

use crate::{client, issue_reference::ConfiguredProject, print_json};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Append {
    pub request_id: Uuid,
    pub entry: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Rewrite {
    pub request_id: Uuid,
    pub base_version: i64,
    pub body: String,
}

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Read the live journal or an exact retained version.
    Show {
        /// Workflow state UUID.
        #[arg(long)]
        state: Uuid,
        /// Exact journal version to read.
        #[arg(long)]
        version: Option<i64>,
    },
    /// List version metadata without journal text.
    History {
        /// Workflow state UUID.
        #[arg(long)]
        state: Uuid,
        /// Continuation cursor from journal history.
        #[arg(long)]
        cursor: Option<String>,
    },
    /// Append a UTF-8 entry and record a new version.
    Append {
        /// Workflow state UUID.
        #[arg(long)]
        state: Uuid,
        /// Reuse this ID to retry the same write.
        #[arg(long)]
        request_id: Uuid,
        /// UTF-8 file containing the new entry.
        #[arg(long)]
        file: PathBuf,
    },
    /// Replace the live journal body at an observed version.
    Rewrite {
        /// Workflow state UUID.
        #[arg(long)]
        state: Uuid,
        /// Reuse this ID to retry the same write.
        #[arg(long)]
        request_id: Uuid,
        /// Current version from journal show.
        #[arg(long)]
        base_version: i64,
        /// UTF-8 file containing the replacement journal.
        #[arg(long)]
        file: PathBuf,
    },
}

fn path(project: &str, state: Uuid) -> String {
    format!("/v1/projects/{project}/states/{state}/journal")
}

fn read_text(file: PathBuf, limit: usize) -> Result<String> {
    let mut text = String::new();
    File::open(file)?
        .take(limit as u64 + 1)
        .read_to_string(&mut text)?;
    ensure!(text.len() <= limit, "journal input exceeds {limit} bytes");
    Ok(text)
}

impl Command {
    pub fn run(self, server: &str, project: Option<&str>) -> Result<()> {
        let api = client::Api::new(server)?;
        let key = crate::api_key::read()?;
        let project = ConfiguredProject {
            api: &api,
            owner_key: &key,
        }
        .resolve_owner_project(project)?;
        let request = match self {
            Self::Show { state, version } => {
                let request = api.get(&path(&project, state), &key);
                match version {
                    Some(version) => request.query(&[("version", version)]),
                    None => request,
                }
            }
            Self::History { state, cursor } => {
                let request = api.get(&format!("{}/versions", path(&project, state)), &key);
                match cursor {
                    Some(cursor) => request.query(&[("cursor", cursor)]),
                    None => request,
                }
            }
            Self::Append {
                state,
                request_id,
                file,
            } => api.post(
                &path(&project, state),
                &key,
                &Append {
                    request_id,
                    entry: read_text(file, JOURNAL_ENTRY_LIMIT)?,
                },
            ),
            Self::Rewrite {
                state,
                request_id,
                base_version,
                file,
            } => api
                .request(Method::PUT, &path(&project, state), &key)
                .json(&Rewrite {
                    request_id,
                    base_version,
                    body: read_text(file, JOURNAL_BODY_LIMIT)?,
                }),
        };
        print_json(&client::request_bounded(request, 512 * 1024)?)
    }
}
