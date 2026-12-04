use anyhow::{Result, anyhow, ensure};
use uuid::Uuid;

use super::{Entry, validate_manifest};
use crate::artifacts::Receipt;
use crate::client;
use crate::issue_reference::{ConfiguredProject, IssueReference};

// Sixteen manifest entries with 240-byte paths and hex digests fit in 8 KiB.
const MAX_METADATA_BYTES: u64 = 8 * 1024;

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Print the current version receipt for an exact folder name.
    Current { issue: IssueReference, name: String },
    /// Show the manifest of an exact folder version.
    Show {
        issue: IssueReference,
        version: Uuid,
        /// Print the manifest as JSON.
        #[arg(long)]
        json: bool,
    },
}

impl Command {
    pub(crate) fn run(self, project: &ConfiguredProject<'_>) -> Result<()> {
        match self {
            Self::Current { issue, name } => {
                let issue = project.resolve(&issue)?;
                let request = project
                    .api
                    .get(&format!("/v1/issues/{issue}/folders"), project.owner_key)
                    .query(&[("name", name)]);
                let bytes = client::request_bounded(request, MAX_METADATA_BYTES)?;
                let receipt: Receipt = serde_json::from_slice(&bytes)
                    .map_err(|_| anyhow!("invalid folder version receipt"))?;
                ensure!(
                    Uuid::parse_str(&receipt.version_id).is_ok() && receipt.issue_version > 0,
                    "invalid folder version receipt"
                );
                println!("{}", serde_json::to_string_pretty(&receipt)?);
                Ok(())
            }
            Self::Show {
                issue,
                version,
                json,
            } => {
                let issue = project.resolve(&issue)?;
                let request = project.api.get(
                    &format!("/v1/issues/{issue}/folders/{version}"),
                    project.owner_key,
                );
                let bytes = client::request_bounded(request, MAX_METADATA_BYTES)?;
                let entries: Vec<Entry> = serde_json::from_slice(&bytes)
                    .map_err(|_| anyhow!("invalid folder manifest response"))?;
                validate_manifest(entries.iter())?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&entries)?);
                } else {
                    println!("PATH\tBYTES\tSHA-256");
                    for entry in entries {
                        println!("{}\t{}\t{}", entry.path, entry.bytes, entry.sha256);
                    }
                }
                Ok(())
            }
        }
    }
}
