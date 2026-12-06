//! Single-file evidence. Names are labels and are never used as filesystem paths.
pub(crate) mod folder;

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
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

pub(crate) fn check_name(name: &str) -> std::result::Result<(), Error> {
    if !shunt::workflow::valid_artifact_name(name) {
        return Err(Error::Invalid(
            "artifact name must contain 1 to 128 bytes without control characters",
        ));
    }
    Ok(())
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Reaffirm {
    pub name: String,
    pub source_version: Uuid,
    pub base_version: i64,
    pub request_id: Uuid,
}

#[derive(Deserialize, Serialize, ts_rs::TS)]
pub struct Receipt {
    pub version_id: String,
    pub issue_version: i64,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct FindVersion {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<Uuid>,
}

#[derive(clap::Args, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListNames {
    /// Continue after the name returned as next_after.
    #[arg(long)]
    pub after: Option<String>,
}

#[derive(clap::Args, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ShowVersions {
    pub name: String,
    /// Read older history before the issue version returned as next_before.
    #[arg(long)]
    pub before: Option<i64>,
}

#[derive(Deserialize, Serialize, ts_rs::TS)]
pub(crate) struct NamePage {
    pub items: Vec<FileName>,
    pub next_after: Option<String>,
}

#[derive(Deserialize, Serialize, ts_rs::TS)]
pub(crate) struct FileName {
    pub name: String,
    #[serde(flatten)]
    pub current: Receipt,
}

#[derive(Deserialize, Serialize, ts_rs::TS)]
pub(crate) struct VersionPage {
    pub name: String,
    pub current: Receipt,
    pub history: Vec<Receipt>,
    pub next_before: Option<i64>,
}

#[derive(clap::Subcommand)]
pub enum Command {
    /// List current versions of named files on an issue.
    List {
        issue: IssueReference,
        #[command(flatten)]
        query: ListNames,
        /// Print the page as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show the current version and older versions of an exact file name.
    Show {
        issue: IssueReference,
        #[command(flatten)]
        query: ShowVersions,
        /// Print the page as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Publish a new immutable version of a named file (up to 64 KiB).
    ///
    /// Agents pass the issue UUID and use their admitted execution's credentials.
    /// Keep the request ID for an exact retry while the same claim remains live.
    Upload {
        issue: IssueReference,
        name: String,
        file: PathBuf,
        #[arg(long)]
        base_version: i64,
        #[arg(long, default_value_t = Uuid::new_v4())]
        request_id: Uuid,
    },
    /// Reaffirm the current file or folder version for this state visit.
    Reaffirm {
        issue: IssueReference,
        name: String,
        source_version: Uuid,
        #[arg(long)]
        base_version: i64,
        #[arg(long)]
        request_id: Uuid,
    },
    /// Find the current version of a named file.
    Current { issue: IssueReference, name: String },
    /// Download a named file into a new local file.
    Get {
        issue: IssueReference,
        name: String,
        /// Exact version UUID. Defaults to the current version.
        #[arg(long)]
        version: Option<Uuid>,
        /// Create this destination file.
        #[arg(long)]
        out: PathBuf,
    },
    /// Download the exact version into a new local file.
    Download {
        /// Issue UUID, project/number, or number in the configured project.
        issue: IssueReference,
        version: Uuid,
        file: PathBuf,
    },
    /// Publish, inspect, or download folder snapshots.
    Folder {
        #[command(subcommand)]
        command: folder::Command,
    },
}

impl Command {
    pub fn run(self, endpoint: &str) -> Result<()> {
        let api = client::Api::new(endpoint)?;
        let key = crate::api_key::read()?;
        let project = ConfiguredProject {
            api: &api,
            owner_key: &key,
        };
        match self {
            Self::Folder { command } => command.run(&project),
            Self::List { issue, query, json } => {
                let path = project.owner_issue_path(&issue)?;
                let bytes = client::request(
                    api.get(&format!("{path}/artifacts/names"), &key)
                        .query(&query),
                )
                .with_context(|| format!("list file artifacts at {path}"))?;
                if json {
                    return crate::print_json(&bytes);
                }
                let page: NamePage = serde_json::from_slice(&bytes)?;
                if page.items.is_empty() {
                    println!("No file artifacts on this page.");
                } else {
                    println!("NAME\tVERSION ID\tISSUE VERSION");
                    for item in page.items {
                        println!(
                            "{:?}\t{}\t{}",
                            item.name, item.current.version_id, item.current.issue_version
                        );
                    }
                }
                if let Some(next) = page.next_after {
                    println!("Next --after value: {next:?}");
                }
                Ok(())
            }
            Self::Show { issue, query, json } => {
                let path = project.owner_issue_path(&issue)?;
                let bytes = client::request(
                    api.get(&format!("{path}/artifacts/versions"), &key)
                        .query(&query),
                )
                .with_context(|| format!("show file artifact {:?} at {path}", query.name))?;
                if json {
                    return crate::print_json(&bytes);
                }
                let page: VersionPage = serde_json::from_slice(&bytes)?;
                println!("File artifact {:?}", page.name);
                println!("VERSION ID\tISSUE VERSION\tSTATUS");
                println!(
                    "{}\t{}\tcurrent",
                    page.current.version_id, page.current.issue_version
                );
                for version in page.history {
                    println!("{}\t{}\thistory", version.version_id, version.issue_version);
                }
                if let Some(next) = page.next_before {
                    println!("Next --before value: {next}");
                }
                Ok(())
            }
            Self::Upload {
                issue,
                name,
                file,
                base_version,
                request_id,
            } => {
                let (path, key) = if crate::agent_issue_selected() {
                    let (run, execution, key) = crate::require_agent_work_credentials()?;
                    let IssueReference::Id(issue) = issue else {
                        anyhow::bail!("agent artifact uploads require an issue UUID");
                    };
                    (
                        format!("/v1/agents/{run}/executions/{execution}/issues/{issue}"),
                        key,
                    )
                } else {
                    (project.owner_issue_path(&issue)?, key)
                };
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
                    .request(reqwest::Method::POST, &format!("{path}/artifacts"), &key)
                    .query(&meta)
                    .body(bytes);
                crate::print_json(&client::request(req)?)
            }
            Self::Reaffirm {
                issue,
                name,
                source_version,
                base_version,
                request_id,
            } => {
                let issue = project.resolve(&issue)?;
                let body = Reaffirm {
                    name,
                    source_version,
                    base_version,
                    request_id,
                };
                crate::print_json(&client::request(api.post(
                    &format!("/v1/issues/{issue}/artifacts/reaffirm"),
                    &key,
                    &body,
                ))?)
            }
            Self::Current { issue, name } => {
                let path = project.owner_issue_path(&issue)?;
                let query = FindVersion {
                    name,
                    version: None,
                };
                crate::print_json(&read_version(&project, &path, &query)?)
            }
            Self::Get {
                issue,
                name,
                version,
                out,
            } => {
                let issue = project.resolve(&issue)?;
                let query = FindVersion { name, version };
                let bytes = read_version(&project, &format!("/v1/issues/{issue}"), &query)
                    .with_context(|| {
                        format!("find file artifact {:?} on issue {issue}", query.name)
                    })?;
                let receipt: Receipt = serde_json::from_slice(&bytes)?;
                let resolved =
                    Uuid::parse_str(&receipt.version_id).context("invalid artifact version ID")?;
                ensure!(
                    version.is_none_or(|requested| requested == resolved),
                    "server did not return the requested artifact version"
                );
                download(&project, &format!("/v1/issues/{issue}"), resolved, out)
            }
            Self::Download {
                issue,
                version,
                file,
            } => {
                let path = project.owner_issue_path(&issue)?;
                download(&project, &path, version, file)
            }
        }
    }
}

fn read_version(
    project: &ConfiguredProject<'_>,
    issue_path: &str,
    query: &FindVersion,
) -> Result<Vec<u8>> {
    client::request(
        project
            .api
            .get(&format!("{issue_path}/artifacts"), project.owner_key)
            .query(query),
    )
}

fn download(
    project: &ConfiguredProject<'_>,
    issue_path: &str,
    version: Uuid,
    file: PathBuf,
) -> Result<()> {
    let bytes = client::request(project.api.get(
        &format!("{issue_path}/artifacts/{version}"),
        project.owner_key,
    ))?;
    let parent = file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    staged.write_all(&bytes)?;
    staged.persist_noclobber(file)?;
    Ok(())
}
