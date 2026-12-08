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

use crate::issue_reference::{ConfiguredProject, IssueReference, RunIssueScope};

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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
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
    pub version: i64,
    pub issue_version: i64,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct FindVersion {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<i64>,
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
    /// Case-sensitive artifact name.
    pub name: String,
    /// Read older history before the artifact version returned as next_before.
    #[arg(long, value_parser = clap::value_parser!(i64).range(1..))]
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
    pub version: i64,
    pub issue_version: i64,
    pub kind: ArtifactKind,
    pub content_type: Option<String>,
}

#[derive(Deserialize, Serialize, ts_rs::TS)]
pub(crate) struct VersionPage {
    pub name: String,
    pub current: ArtifactRevision,
    pub history: Vec<ArtifactRevision>,
    pub next_before: Option<i64>,
}

#[derive(Deserialize, Serialize, ts_rs::TS)]
pub(crate) struct ArtifactRevision {
    #[serde(flatten)]
    pub metadata: Version,
    #[serde(
        default,
        deserialize_with = "present_manifest",
        skip_serializing_if = "Option::is_none"
    )]
    #[ts(optional)]
    pub manifest: Option<Vec<folder::Entry>>,
}

fn present_manifest<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Vec<folder::Entry>>, D::Error> {
    Vec::deserialize(deserializer).map(Some)
}

impl ArtifactRevision {
    fn validate_manifest(&self) -> Result<()> {
        match (self.metadata.kind, self.manifest.as_deref()) {
            (ArtifactKind::Folder, Some(entries)) => folder::validate_manifest(entries.iter()),
            (ArtifactKind::Folder, None) => anyhow::bail!("missing folder manifest"),
            (_, Some(_)) => anyhow::bail!("unexpected manifest for non-folder artifact"),
            (_, None) => Ok(()),
        }
    }
}

#[derive(clap::Subcommand)]
pub enum Command {
    /// List current artifact versions on an issue.
    List {
        /// Issue UUID, instance/project/number, or number in scope.
        issue: IssueReference,
        #[command(flatten)]
        query: ListNames,
        /// Print the page as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show an artifact’s versions and folder manifests.
    Show {
        /// Issue UUID, instance/project/number, or number in scope.
        issue: IssueReference,
        #[command(flatten)]
        query: ShowVersions,
        /// Print the page as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Attach a new artifact version.
    #[command(group(clap::ArgGroup::new("artifact_input").required(true)
        .args(["file", "folder", "text", "link", "pull_request"])))]
    Attach {
        /// Issue UUID, instance/project/number, or number in scope.
        issue: IssueReference,
        /// Case-sensitive artifact name.
        name: String,
        /// Read a file from this path (up to 64 KiB).
        #[arg(long)]
        file: Option<PathBuf>,
        /// Snapshot a directory containing 1 to 16 regular files.
        #[arg(long)]
        folder: Option<PathBuf>,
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
        #[arg(long, conflicts_with_all = ["folder", "link", "pull_request"])]
        content_type: Option<String>,
        /// Issue version from issue show.
        #[arg(long)]
        base_version: i64,
        /// Reuse this ID to retry the same attachment.
        #[arg(long, default_value_t = Uuid::new_v4())]
        request_id: Uuid,
    },
    /// Reaffirm the current artifact version for this state visit.
    Reaffirm {
        /// Issue UUID, instance/project/number, or number in scope.
        issue: IssueReference,
        /// Case-sensitive artifact name.
        name: String,
        /// UUID of the current artifact version.
        source_version: Uuid,
        /// Issue version from issue show.
        #[arg(long)]
        base_version: i64,
        /// Reuse this ID to retry the same reaffirmation.
        #[arg(long)]
        request_id: Uuid,
    },
    /// Find the current version of an artifact.
    Current {
        /// Issue UUID, instance/project/number, or number in scope.
        issue: IssueReference,
        /// Case-sensitive artifact name.
        name: String,
    },
    /// Download an artifact to a new local path.
    Get {
        /// Issue UUID, instance/project/number, or number in scope.
        issue: IssueReference,
        /// Case-sensitive artifact name.
        name: String,
        /// Artifact version number. Defaults to the current version.
        #[arg(long, value_parser = clap::value_parser!(i64).range(1..))]
        version: Option<i64>,
        /// Create this destination file or directory.
        #[arg(long)]
        out: PathBuf,
    },
}

impl Command {
    pub fn run(self, endpoint: &str, selector: Option<&str>) -> Result<()> {
        let api = client::Api::new(endpoint)?;
        let key = crate::api_key::read()?;
        let project = ConfiguredProject {
            api: &api,
            owner_key: &key,
        };
        match self {
            Self::List { issue, query, json } => {
                let path = project.owner_show_path(&issue, selector)?;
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
                    println!("NAME\tVERSION\tVERSION ID\tISSUE VERSION\tKIND\tCONTENT TYPE");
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
                let path = project.owner_show_path(&issue, selector)?;
                // At most 33 folder manifests with 16 bounded entries each.
                let bytes = client::request_bounded(
                    api.get(&format!("{path}/artifacts/versions"), &key)
                        .query(&query),
                    512 * 1024,
                )
                .with_context(|| format!("show artifact {:?} at {path}", query.name))?;
                let page: VersionPage =
                    serde_json::from_slice(&bytes).context("invalid artifact history response")?;
                for revision in std::iter::once(&page.current).chain(&page.history) {
                    revision.validate_manifest()?;
                }
                if json {
                    return crate::print_json(&bytes);
                }
                println!("Artifact {:?}", page.name);
                println!("VERSION\tVERSION ID\tISSUE VERSION\tKIND\tCONTENT TYPE\tSTATUS");
                print_revision(&page.current, "current");
                for revision in &page.history {
                    print_revision(revision, "history");
                }
                if let Some(next) = page.next_before {
                    println!("Next --before value: {next}");
                }
                Ok(())
            }
            Self::Attach {
                issue,
                name,
                file,
                folder,
                text,
                link,
                pull_request,
                content_type,
                base_version,
                request_id,
            } => {
                if let Some(directory) = folder {
                    ensure!(
                        !crate::agent_issue_selected()
                            && matches!(
                                crate::api_key::Kind::of(&key),
                                Some(
                                    crate::api_key::Kind::Owner | crate::api_key::Kind::Integration
                                )
                            ),
                        "--folder is unavailable with this credential"
                    );
                    return folder::attach(
                        &project,
                        &issue,
                        selector,
                        &directory,
                        folder::Publish {
                            name,
                            request_id,
                            base_version,
                        },
                    );
                }
                let mut scope = RunIssueScope::default();
                let (path, key, selected) = if crate::agent_issue_selected() {
                    ensure!(
                        selector.is_none(),
                        "--project is not supported for run artifact attachment"
                    );
                    let (run, execution, key) = crate::require_agent_work_credentials()?;
                    let (issue, selected) = scope.operand(&issue)?;
                    (
                        format!("/v1/agents/{run}/executions/{execution}/issues/{issue}"),
                        key,
                        selected.map(str::to_owned),
                    )
                } else {
                    (project.owner_show_path(&issue, selector)?, key, None)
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
                    project: selected,
                };
                let req = api
                    .request(reqwest::Method::POST, &format!("{path}/artifacts"), &key)
                    .query(&meta)
                    .body(bytes);
                crate::print_json(&client::request(scope.apply(req))?)
            }
            Self::Reaffirm {
                issue,
                name,
                source_version,
                base_version,
                request_id,
            } => {
                let path = project.owner_show_path(&issue, selector)?;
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
                let path = project.owner_show_path(&issue, selector)?;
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
                let path = project.owner_show_path(&issue, selector)?;
                let query = FindVersion { name, version };
                let bytes = read_version(&project, &path, &query)
                    .with_context(|| format!("find artifact {:?} at {path}", query.name))?;
                let receipt: Version = serde_json::from_slice(&bytes)?;
                let resolved =
                    Uuid::parse_str(&receipt.version_id).context("invalid artifact version ID")?;
                ensure!(
                    version.is_none_or(|requested| requested == receipt.version)
                        && receipt.version > 0,
                    "server did not return the requested artifact version"
                );
                if receipt.kind.is_blob() {
                    download(&project, &path, resolved, out)
                } else {
                    folder::download(&project, &format!("{path}/folders/{resolved}"), &out)
                }
            }
        }
    }
}

fn format_version(version: &Version) -> String {
    format!(
        "v{}\t{}\t{}\t{}\t{}",
        version.version,
        version.version_id,
        version.issue_version,
        version.kind.as_str(),
        version.content_type.as_deref().unwrap_or("-")
    )
}

fn print_revision(revision: &ArtifactRevision, status: &str) {
    println!("{}\t{status}", format_version(&revision.metadata));
    if let Some(entries) = &revision.manifest {
        println!("  PATH\tBYTES\tSHA-256");
        for entry in entries {
            println!("  {}\t{}\t{}", entry.path, entry.bytes, entry.sha256);
        }
    }
}

fn read_version(
    project: &ConfiguredProject<'_>,
    issue_path: &str,
    query: &FindVersion,
) -> Result<Vec<u8>> {
    client::request_bounded(
        project
            .api
            .get(&format!("{issue_path}/artifacts"), project.owner_key)
            .query(query),
        8 * 1024,
    )
}

fn download(
    project: &ConfiguredProject<'_>,
    issue_path: &str,
    version: Uuid,
    file: PathBuf,
) -> Result<()> {
    let bytes = client::request_bounded(
        project.api.get(
            &format!("{issue_path}/artifacts/{version}"),
            project.owner_key,
        ),
        LIMIT as u64,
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
