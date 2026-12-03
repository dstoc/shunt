//! Single-file evidence. Names are labels and are never used as filesystem paths.
pub(crate) mod folder;

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Result, ensure};
use axum::body::Bytes;
use ring::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::issue_reference::{ConfiguredProject, IssueReference};

use crate::{client, store::Error};

pub const LIMIT: usize = 64 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Upload {
    pub name: String,
    pub request_id: Uuid,
    pub base_version: i64,
    pub sha256: String,
}

pub struct Checked {
    pub upload: Upload,
    pub digest: [u8; 32],
    pub bytes: Bytes,
}

impl Upload {
    pub fn check(self, bytes: Bytes) -> std::result::Result<Checked, Error> {
        check_name(&self.name)?;
        if bytes.len() > LIMIT || self.base_version < 1 {
            return Err(Error::Invalid("invalid artifact size or base version"));
        }
        let hash = digest(&SHA256, &bytes);
        if hex::encode(hash) != self.sha256 {
            return Err(Error::Invalid("artifact SHA-256 mismatch"));
        }
        Ok(Checked {
            upload: self,
            digest: hash.as_ref().try_into().unwrap(),
            bytes,
        })
    }
}

fn check_name(name: &str) -> std::result::Result<(), Error> {
    if !shunt::workflow::valid_artifact_name(name) {
        return Err(Error::Invalid(
            "artifact name must contain 1 to 128 bytes without control characters",
        ));
    }
    Ok(())
}

#[derive(Serialize)]
pub struct Receipt {
    pub version_id: String,
    pub issue_version: i64,
}

#[derive(clap::Subcommand)]
pub enum Command {
    /// Publish a new immutable version of a named file (up to 64 KiB).
    Upload {
        issue: IssueReference,
        name: String,
        file: PathBuf,
        #[arg(long)]
        base_version: i64,
        #[arg(long, default_value_t = Uuid::new_v4())]
        request_id: Uuid,
    },
    /// Find the current version of a named file.
    Current { issue: IssueReference, name: String },
    /// Download the exact version into a new local file.
    Download {
        issue: IssueReference,
        version: Uuid,
        file: PathBuf,
    },
}

impl Command {
    pub fn run(self, endpoint: &str) -> Result<()> {
        let api = client::Api::new(endpoint)?;
        let key = crate::secret("SHUNT_USER_KEY")?;
        let project = ConfiguredProject {
            api: &api,
            owner_key: &key,
        };
        match self {
            Self::Upload {
                issue,
                name,
                file,
                base_version,
                request_id,
            } => {
                let issue = project.resolve(issue)?;
                let mut bytes = Vec::new();
                File::open(file)?
                    .take(LIMIT as u64 + 1)
                    .read_to_end(&mut bytes)?;
                ensure!(bytes.len() <= LIMIT, "artifact exceeds 64 KiB");
                let meta = Upload {
                    name,
                    request_id,
                    base_version,
                    sha256: hex::encode(digest(&SHA256, &bytes)),
                };
                let req = api
                    .request(
                        reqwest::Method::POST,
                        &format!("/v1/issues/{issue}/artifacts"),
                        &key,
                    )
                    .query(&meta)
                    .body(bytes);
                crate::print_json(&client::request(req)?)
            }
            Self::Current { issue, name } => {
                let issue = project.resolve(issue)?;
                let req = api
                    .get(&format!("/v1/issues/{issue}/artifacts"), &key)
                    .query(&[("name", name)]);
                crate::print_json(&client::request(req)?)
            }
            Self::Download {
                issue,
                version,
                file,
            } => {
                let issue = project.resolve(issue)?;
                let bytes = client::request(
                    api.get(&format!("/v1/issues/{issue}/artifacts/{version}"), &key),
                )?;
                let parent = file
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new("."));
                let mut staged = tempfile::NamedTempFile::new_in(parent)?;
                staged.write_all(&bytes)?;
                staged.persist_noclobber(file)?;
                Ok(())
            }
        }
    }
}
