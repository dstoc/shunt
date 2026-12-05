use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, ensure};
use rustix::fs::{RenameFlags, renameat_with};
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
    /// Download an exact folder version into a new local directory.
    Download {
        issue: IssueReference,
        version: Uuid,
        /// Create this destination directory.
        #[arg(long)]
        out: PathBuf,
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
                let entries =
                    read_manifest(project, &format!("/v1/issues/{issue}/folders/{version}"))?;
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
            Self::Download {
                issue,
                version,
                out,
            } => {
                let issue = project.resolve(&issue)?;
                download(
                    project,
                    &format!("/v1/issues/{issue}/folders/{version}"),
                    &out,
                )
            }
        }
    }
}

fn read_manifest(project: &ConfiguredProject<'_>, route: &str) -> Result<Vec<Entry>> {
    let request = project.api.get(route, project.owner_key);
    let bytes = client::request_bounded(request, MAX_METADATA_BYTES)?;
    let entries: Vec<Entry> =
        serde_json::from_slice(&bytes).map_err(|_| anyhow!("invalid folder manifest response"))?;
    validate_manifest(entries.iter())?;
    Ok(entries)
}

fn download(project: &ConfiguredProject<'_>, route: &str, out: &Path) -> Result<()> {
    let name = out
        .file_name()
        .context("expected a destination directory name")?;
    let parent = out
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = fs::canonicalize(parent).context("resolve destination parent")?;
    let destination = parent.join(name);
    match destination.symlink_metadata() {
        Err(error) if error.kind() == ErrorKind::NotFound => (),
        Ok(_) => anyhow::bail!("destination already exists"),
        Err(error) => return Err(error.into()),
    }

    let entries = read_manifest(project, route)?;
    let directory = File::open(&parent)?;
    let staged = tempfile::Builder::new()
        .prefix(".shunt-folder-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(&parent)?;
    let member_route = format!("{route}/member");
    for entry in entries {
        let request = project
            .api
            .get(&member_route, project.owner_key)
            .query(&[("path", &entry.path)]);
        let content = client::request_bounded(request, entry.bytes as u64)
            .with_context(|| format!("download folder member {:?}", entry.path))?;
        entry
            .verify(&content)
            .with_context(|| format!("verify folder member {:?}", entry.path))?;
        let path = staged.path().join(&entry.path);
        fs::create_dir_all(path.parent().expect("validated member path has a parent"))?;
        OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)?
            .write_all(&content)?;
    }
    // Publish within the same parent without following or replacing the target.
    renameat_with(
        &directory,
        staged
            .path()
            .file_name()
            .expect("staging directory has a name"),
        &directory,
        name,
        RenameFlags::NOREPLACE,
    )
    .context("publish folder without replacing the destination")?;
    let _ = staged.keep();
    Ok(())
}
