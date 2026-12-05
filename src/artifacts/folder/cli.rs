use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, ensure};
use rustix::fs::{Mode, OFlags, RenameFlags, open, renameat_with};
use tempfile::TempDir;
use uuid::Uuid;

use super::{Entry, Publish, source, validate_manifest};
use crate::artifacts::Receipt;
use crate::client;
use crate::issue_reference::{ConfiguredProject, IssueReference};

// Sixteen manifest entries with 240-byte paths and hex digests fit in 8 KiB.
const MAX_METADATA_BYTES: u64 = 8 * 1024;

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Publish an immutable snapshot of a local directory.
    Upload {
        issue: IssueReference,
        name: String,
        /// A stable directory containing 1 to 16 regular files.
        directory: PathBuf,
        /// The observed issue version.
        #[arg(long)]
        base_version: i64,
        /// Supply and retain a UUID to retry the same upload across invocations.
        #[arg(long, default_value_t = Uuid::new_v4())]
        request_id: Uuid,
    },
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
            Self::Upload {
                issue,
                name,
                directory,
                base_version,
                request_id,
            } => {
                let publish = Publish {
                    name,
                    request_id,
                    base_version,
                };
                publish.validate()?;
                let issue = project.resolve(&issue)?;
                let body = source::encode(&directory)
                    .with_context(|| format!("read source directory {directory:?}"))?;
                let request = project
                    .api
                    .request(
                        reqwest::Method::POST,
                        &format!("/v1/issues/{issue}/folders"),
                        project.owner_key,
                    )
                    .query(&publish)
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(body);
                crate::print_json(&client::request_bounded(request, MAX_METADATA_BYTES)?)
            }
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
    let directory = File::from(
        open(
            parent,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .context("open destination parent")?,
    );
    // Keep path-based staging and cleanup rooted at the same open directory as
    // the final rename, even if the original pathname is renamed or replaced.
    let pinned = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()));
    verify_parent(&pinned, &directory).context("access pinned directory through /proc")?;
    match pinned.join(name).symlink_metadata() {
        Err(error) if error.kind() == ErrorKind::NotFound => (),
        Ok(_) => anyhow::bail!("destination already exists"),
        Err(error) => return Err(error.into()),
    }

    let entries = read_manifest(project, route)?;
    let staged = tempfile::Builder::new()
        .prefix(".shunt-folder-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(&pinned)?;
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
    publish(parent, &directory, staged, name)
}

fn verify_parent(path: &Path, directory: &File) -> Result<()> {
    let opened = directory.metadata()?;
    let current = fs::metadata(path).context("resolve destination parent")?;
    ensure!(
        (opened.dev(), opened.ino()) == (current.dev(), current.ino()),
        "destination parent changed"
    );
    Ok(())
}

fn publish(parent: &Path, directory: &File, staged: TempDir, name: &std::ffi::OsStr) -> Result<()> {
    verify_parent(parent, directory)?;
    // Both names are relative to the pinned parent. A late target wins.
    renameat_with(
        directory,
        staged
            .path()
            .file_name()
            .expect("staging directory has a name"),
        directory,
        name,
        RenameFlags::NOREPLACE,
    )
    .context("publish folder without replacing the destination")?;
    let _ = staged.keep();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_refuses_a_late_destination_or_replaced_parent() -> Result<()> {
        let root = tempfile::tempdir()?;
        let parent = root.path().join("parent");
        fs::create_dir(&parent)?;
        let directory = File::open(&parent)?;
        let pinned = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()));
        let name = std::ffi::OsStr::new("proof");

        let staged = tempfile::tempdir_in(&pinned)?;
        fs::write(staged.path().join("member"), b"verified")?;
        fs::write(parent.join(name), b"late destination")?;
        let error = publish(&parent, &directory, staged, name).unwrap_err();
        assert!(error.to_string().contains("without replacing"));
        assert_eq!(fs::read(parent.join(name))?, b"late destination");
        assert_eq!(fs::read_dir(&parent)?.count(), 1);

        let staged = tempfile::tempdir_in(&pinned)?;
        let moved = root.path().join("moved");
        fs::rename(&parent, &moved)?;
        fs::create_dir(&parent)?;
        fs::write(staged.path().join("member"), b"verified")?;
        let error = publish(&parent, &directory, staged, name).unwrap_err();
        assert_eq!(error.to_string(), "destination parent changed");
        assert_eq!(fs::read_dir(&parent)?.count(), 0);
        assert_eq!(fs::read_dir(&moved)?.count(), 1);
        assert_eq!(fs::read(moved.join(name))?, b"late destination");
        Ok(())
    }
}
