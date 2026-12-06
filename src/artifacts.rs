//! Blob-backed evidence. Names are labels and are never used as filesystem paths.
pub(crate) mod folder;

use std::cell::Cell;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use axum::body::Bytes;
use ring::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};
use shunt::workflow_graph::ArtifactKind;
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
    #[serde(default = "file_kind")]
    pub kind: ArtifactKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
}

const fn file_kind() -> ArtifactKind {
    ArtifactKind::File
}

pub struct Checked {
    pub(crate) upload: Upload,
    pub(crate) digest: [u8; 32],
    pub(crate) bytes: Bytes,
}

impl Upload {
    pub fn check(mut self, bytes: Bytes) -> std::result::Result<Checked, Error> {
        check_name(&self.name)?;
        if bytes.len() > LIMIT || self.base_version < 1 {
            return Err(Error::Invalid("invalid artifact size or base version"));
        }
        if self.kind == ArtifactKind::Text && self.content_type.is_none() {
            self.content_type = Some("text/plain".into());
        }
        validate_content_type(self.kind, self.content_type.as_deref())?;
        validate_payload(self.kind, &bytes)?;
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

pub(crate) fn validate_content_type(
    kind: ArtifactKind,
    content_type: Option<&str>,
) -> std::result::Result<(), Error> {
    match (kind, content_type) {
        (ArtifactKind::Text, None) => Err(Error::Invalid("text artifacts require a content type")),
        (ArtifactKind::Text | ArtifactKind::File, Some(media))
            if media == media.trim()
                && media.len() <= 128
                && media.bytes().all(|b| matches!(b, b' '..=b'~'))
                && media.parse::<mime::Mime>().is_ok_and(|parsed| {
                    !parsed.type_().as_str().contains('*')
                        && !parsed.subtype().as_str().is_empty()
                        && !parsed.subtype().as_str().contains('*')
                }) =>
        {
            Ok(())
        }
        (ArtifactKind::Text | ArtifactKind::File, Some(_)) => {
            Err(Error::Invalid("invalid artifact content type"))
        }
        (_, Some(_)) => Err(Error::Invalid(
            "only text and file artifacts accept a content type",
        )),
        (_, None) => Ok(()),
    }
}

pub(crate) fn validate_payload(kind: ArtifactKind, bytes: &[u8]) -> std::result::Result<(), Error> {
    match kind {
        ArtifactKind::File => Ok(()),
        ArtifactKind::Text => std::str::from_utf8(bytes)
            .map(|_| ())
            .map_err(|_| Error::Invalid("text artifact must be UTF-8")),
        ArtifactKind::Link | ArtifactKind::PullRequest => {
            let https_only = kind == ArtifactKind::PullRequest;
            if std::str::from_utf8(bytes).is_ok_and(|url| valid_url(url, https_only)) {
                return Ok(());
            }
            Err(Error::Invalid(if https_only {
                "pull request artifacts require an absolute HTTPS URL without credentials"
            } else {
                "link artifacts require an absolute HTTP(S) URL without credentials"
            }))
        }
        ArtifactKind::Folder => Err(Error::Invalid("use the folder snapshot upload for folders")),
    }
}

fn valid_url(raw: &str, https_only: bool) -> bool {
    // The URL parser repairs some malformed special URLs. Require the input
    // to have an explicit scheme and authority and to need no such repair.
    let Some((scheme, rest)) = raw.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let has_violation = Cell::new(false);
    !authority.is_empty()
        && !authority.contains('@')
        && !raw.contains('\\')
        && !raw.chars().any(|c| c.is_whitespace() || c.is_control())
        && (scheme.eq_ignore_ascii_case("https")
            || !https_only && scheme.eq_ignore_ascii_case("http"))
        && reqwest::Url::options()
            .syntax_violation_callback(Some(&|_| has_violation.set(true)))
            .parse(raw)
            .is_ok_and(|url| url.has_host() && !has_violation.get())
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
    pub items: Vec<ArtifactName>,
    pub next_after: Option<String>,
}

#[derive(Deserialize, Serialize, ts_rs::TS)]
pub(crate) struct ArtifactName {
    pub name: String,
    #[serde(flatten)]
    pub current: Version,
}

#[derive(Deserialize, Serialize, ts_rs::TS)]
pub struct Version {
    pub version_id: String,
    pub issue_version: i64,
    pub kind: ArtifactKind,
    pub content_type: Option<String>,
}

#[derive(Deserialize, Serialize, ts_rs::TS)]
pub(crate) struct VersionPage {
    pub name: String,
    pub current: Version,
    pub history: Vec<Version>,
    pub next_before: Option<i64>,
}

#[derive(clap::Subcommand)]
pub enum Command {
    /// List current versions of non-folder artifacts on an issue.
    List {
        issue: IssueReference,
        #[command(flatten)]
        query: ListNames,
        /// Print the page as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show the current and older non-folder versions of an artifact.
    Show {
        issue: IssueReference,
        #[command(flatten)]
        query: ShowVersions,
        /// Print the page as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Publish a new file, text, link, or pull request reference (up to 64 KiB).
    ///
    /// Agents use their admitted execution's credentials and project scope.
    /// Keep the request ID for an exact retry while the same claim remains live.
    #[command(group(clap::ArgGroup::new("artifact_input").required(true)
        .args(["file", "text", "link", "pull_request"])))]
    Upload {
        issue: IssueReference,
        name: String,
        /// Read a file from this path.
        file: Option<PathBuf>,
        /// Read UTF-8 text from stdin (defaults to text/plain).
        #[arg(long)]
        text: bool,
        /// Publish an absolute HTTP(S) URL.
        #[arg(long)]
        link: Option<String>,
        /// Publish a caller-declared pull request URL (HTTPS only).
        #[arg(long)]
        pull_request: Option<String>,
        /// Declare a file or text media type for workflow gates.
        #[arg(long, conflicts_with_all = ["link", "pull_request"])]
        content_type: Option<String>,
        #[arg(long)]
        base_version: i64,
        #[arg(long, default_value_t = Uuid::new_v4())]
        request_id: Uuid,
    },
    /// Reaffirm the current artifact version for this state visit.
    Reaffirm {
        issue: IssueReference,
        name: String,
        source_version: Uuid,
        #[arg(long)]
        base_version: i64,
        #[arg(long)]
        request_id: Uuid,
    },
    /// Find the current non-folder version of an artifact.
    Current { issue: IssueReference, name: String },
    /// Download an artifact by name into a new local file.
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
                .with_context(|| format!("list artifacts at {path}"))?;
                if json {
                    return crate::print_json(&bytes);
                }
                let page: NamePage = serde_json::from_slice(&bytes)?;
                if page.items.is_empty() {
                    println!("No artifacts on this page.");
                } else {
                    println!("NAME\tVERSION ID\tISSUE VERSION\tKIND\tCONTENT TYPE");
                    for item in page.items {
                        println!("{:?}\t{}", item.name, format_version(&item.current));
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
                .with_context(|| format!("show artifact {:?} at {path}", query.name))?;
                if json {
                    return crate::print_json(&bytes);
                }
                let page: VersionPage = serde_json::from_slice(&bytes)?;
                println!("Artifact {:?}", page.name);
                println!("VERSION ID\tISSUE VERSION\tKIND\tCONTENT TYPE\tSTATUS");
                println!("{}\tcurrent", format_version(&page.current));
                for version in page.history {
                    println!("{}\thistory", format_version(&version));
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
                text,
                link,
                pull_request,
                content_type,
                base_version,
                request_id,
            } => {
                let (path, key) = if crate::agent_issue_selected() {
                    let (run, execution, key) = crate::require_agent_work_credentials()?;
                    let issue = crate::issue_reference::resolve_agent_issue(
                        &api,
                        &key,
                        (run, execution),
                        &issue,
                    )?;
                    (
                        format!("/v1/agents/{run}/executions/{execution}/issues/{issue}"),
                        key,
                    )
                } else {
                    (project.owner_issue_path(&issue)?, key)
                };
                let (kind, bytes) = match (file, text, link, pull_request) {
                    (Some(file), false, None, None) => {
                        let mut bytes = Vec::new();
                        File::open(file)?
                            .take(LIMIT as u64 + 1)
                            .read_to_end(&mut bytes)?;
                        (ArtifactKind::File, bytes)
                    }
                    (None, true, None, None) => {
                        let mut bytes = Vec::new();
                        std::io::stdin()
                            .take(LIMIT as u64 + 1)
                            .read_to_end(&mut bytes)?;
                        (ArtifactKind::Text, bytes)
                    }
                    (None, false, Some(link), None) => (ArtifactKind::Link, link.into_bytes()),
                    (None, false, None, Some(pr)) => (ArtifactKind::PullRequest, pr.into_bytes()),
                    _ => anyhow::bail!("provide exactly one artifact input"),
                };
                ensure!(bytes.len() <= LIMIT, "artifact exceeds 64 KiB");
                let meta = Upload {
                    name,
                    request_id,
                    base_version,
                    sha256: hex::encode(digest(&SHA256, &bytes)),
                    kind,
                    content_type,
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
                let path = project.owner_issue_path(&issue)?;
                let body = Reaffirm {
                    name,
                    source_version,
                    base_version,
                    request_id,
                };
                crate::print_json(&client::request(api.post(
                    &format!("{path}/artifacts/reaffirm"),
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
                let path = project.owner_issue_path(&issue)?;
                let query = FindVersion { name, version };
                let bytes = read_version(&project, &path, &query)
                    .with_context(|| format!("find artifact {:?} at {path}", query.name))?;
                let receipt: Version = serde_json::from_slice(&bytes)?;
                let resolved =
                    Uuid::parse_str(&receipt.version_id).context("invalid artifact version ID")?;
                ensure!(
                    version.is_none_or(|requested| requested == resolved),
                    "server did not return the requested artifact version"
                );
                download(&project, &path, resolved, out)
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

fn format_version(version: &Version) -> String {
    format!(
        "{}\t{}\t{}\t{}",
        version.version_id,
        version.issue_version,
        version.kind.as_str(),
        version.content_type.as_deref().unwrap_or("-")
    )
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_url_payload_requires_valid_absolute_urls() {
        let https = b"https://example.invalid/a%20b?ref=a%2Fb#part";
        assert!(validate_payload(ArtifactKind::Link, https).is_ok());
        assert!(validate_payload(ArtifactKind::PullRequest, https).is_ok());
        assert!(validate_payload(ArtifactKind::Link, b"http://example.invalid").is_ok());
        assert!(validate_payload(ArtifactKind::PullRequest, b"http://example.invalid").is_err());
        for url in [
            &b"https://example.invalid/a%ZZ"[..],
            b"https://example.invalid/a<",
            b"https:///example.invalid/a",
            b"https://example.invalid:bad/a",
            b"https://person:secret@example.invalid/a",
            b"https://@example.invalid/a",
            b"https://example.invalid/a\n",
            b"https://example.invalid/\xff",
            b"//example.invalid/a",
        ] {
            for kind in [ArtifactKind::Link, ArtifactKind::PullRequest] {
                assert!(validate_payload(kind, url).is_err(), "{url:?}");
            }
        }
        assert!(validate_payload(ArtifactKind::Text, b"\xff").is_err());
    }
}
