//! Exact-version reads through the same project-scoped artifact API as the CLI.
use super::super::{Api, Method, Result, Value, ensure, json, parse, read_bounded, schema, tool};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ring::digest::{SHA256, digest};
use serde::Deserialize;
use shunt_api::{
    artifacts::{
        FOLDER_MAX_CONTENT, FOLDER_MAX_FILES, FOLDER_MAX_PATH, FolderEntry, LIMIT, Version,
        valid_artifact_name, valid_folder_path, valid_media_type, valid_url,
    },
    config::ArtifactKind,
};
use uuid::Uuid;

pub(crate) const TOOL: &str = "read_issue_artifact";
const INLINE_TEXT_MAX: usize = 8 * 1024;
const MANIFEST_MAX: usize = 16 * 1024;
const DEFAULT_MIME: &str = "application/octet-stream";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Read {
    project: String,
    issue: String,
    name: String,
    version: i64,
    member_path: Option<String>,
}

pub(super) fn tool_definition() -> Value {
    tool(
        TOOL,
        "Read one exact numbered artifact version. Requires a current route or read-artifacts in the project. Short text and URLs are inline; files and large text arrive in an embedded resource. A folder returns a manifest unless an exact member_path is supplied. URLs are never fetched.",
        schema(
            json!({
                "project":{"type":"string","description":"Project ID in this connection's instance."},
                "issue":{"type":"string","description":"Issue number as a string, or issue UUID."},
                "name":{"type":"string","minLength":1,"maxLength":128,"description":"Exact artifact name."},
                "version":{"type":"integer","minimum":1,"description":"Exact version number from artifact metadata; never resolves to the latest version."},
                "member_path":{"type":"string","minLength":1,"maxLength":FOLDER_MAX_PATH,"description":"Exact relative path from this version's folder manifest."}
            }),
            &["project", "issue", "name", "version"],
        ),
        true,
    )
}

impl Api {
    pub(crate) async fn read_artifact_content(
        &self,
        arguments: Value,
    ) -> Result<(Value, Option<Value>)> {
        let Read {
            project,
            issue,
            name,
            version,
            member_path,
        } = parse(arguments)?;
        ensure!(valid_artifact_name(&name), "invalid artifact name");
        ensure!(version > 0, "expected a positive artifact version");
        ensure!(
            member_path.as_deref().is_none_or(valid_folder_path),
            "invalid folder member path"
        );
        let issue = self.issue(&project, &issue)?;
        let artifacts = format!("{issue}/artifacts");
        // Resolve the name and exact version together; never carry a moving
        // current-version alias over to the second request. Both operations
        // independently require the grant on this project on the Shunt server.
        let metadata: Version = serde_json::from_value(
            self.send_projection::<Version>(
                self.request(Method::GET, artifacts.clone())
                    .query(&[("name", name.as_str())])
                    .query(&[("version", version)]),
            )
            .await?,
        )?;
        let version_id = Uuid::parse_str(&metadata.version_id)
            .map_err(|_| anyhow::anyhow!("invalid Shunt artifact version"))?;
        ensure!(
            metadata.version == version && !version_id.is_nil(),
            "invalid Shunt artifact version"
        );
        let kind = metadata.kind;
        let mut details =
            json!({"name":name,"version":version,"version_id":version_id,"kind":kind});

        let (bytes, uri, candidate, content_type) = if kind == ArtifactKind::Folder {
            let folder = format!("{issue}/folders/{version_id}");
            let Some(path) = member_path else {
                let response =
                    Self::checked_response(self.request(Method::GET, folder), false).await?;
                let manifest: Vec<FolderEntry> =
                    serde_json::from_slice(&read_bounded(response, MANIFEST_MAX).await?)
                        .map_err(|_| anyhow::anyhow!("invalid Shunt folder manifest"))?;
                ensure!(valid_manifest(&manifest), "invalid Shunt folder manifest");
                details["entries"] = json!(manifest);
                return Ok((details, None));
            };
            let response = Self::checked_response(
                self.request(Method::GET, format!("{folder}/member"))
                    .query(&[("path", &path)]),
                false,
            )
            .await?;
            let filename = path.rsplit('/').next().expect("validated path").to_owned();
            details["member_path"] = json!(path);
            (
                read_bounded(response, LIMIT).await?,
                format!("shunt://artifact/{version_id}/member/{path}"),
                filename,
                DEFAULT_MIME,
            )
        } else {
            ensure!(
                member_path.is_none(),
                "member_path requires a folder artifact"
            );
            let response = Self::checked_response(
                self.request(Method::GET, format!("{artifacts}/{version_id}")),
                false,
            )
            .await?;
            let content_type = metadata.content_type.as_deref().unwrap_or(DEFAULT_MIME);
            ensure!(
                valid_media_type(content_type),
                "invalid Shunt artifact media type"
            );
            (
                read_bounded(response, LIMIT).await?,
                format!("shunt://artifact/{version_id}"),
                name,
                content_type,
            )
        };

        details["size"] = json!(bytes.len());
        details["sha256"] = json!(hex::encode(digest(&SHA256, &bytes).as_ref()));
        let inline_text = kind == ArtifactKind::Text && bytes.len() <= INLINE_TEXT_MAX;
        let inline_url = matches!(kind, ArtifactKind::Link | ArtifactKind::PullRequest);
        if inline_text || inline_url {
            let text = std::str::from_utf8(&bytes)
                .map_err(|_| anyhow::anyhow!("invalid Shunt artifact UTF-8"))?;
            if inline_url {
                ensure!(
                    valid_url(text, kind == ArtifactKind::PullRequest),
                    "invalid Shunt artifact URL"
                );
                details["url"] = json!(text);
            } else {
                details["text"] = json!(text);
                details["content_type"] = json!(content_type);
            }
            return Ok((details, None));
        }

        details["filename"] = json!(filename(&candidate, version_id, kind));
        details["content_type"] = json!(content_type);
        details["uri"] = json!(uri);
        let resource = json!({
            "type":"resource",
            "resource":{"uri":uri,"mimeType":content_type,"blob":STANDARD.encode(bytes)}
        });
        Ok((details, Some(resource)))
    }
}

fn valid_manifest(entries: &[FolderEntry]) -> bool {
    if !(1..=FOLDER_MAX_FILES).contains(&entries.len()) {
        return false;
    }
    let mut total = 0;
    let mut prior = None;
    for entry in entries {
        let path = entry.path.as_str();
        if !valid_folder_path(path)
            || prior.is_some_and(|p| p >= path)
            || entry.bytes > LIMIT
            || entry.sha256.len() != 64
            || !entry
                .sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return false;
        }
        total += entry.bytes;
        if total > FOLDER_MAX_CONTENT {
            return false;
        }
        prior = Some(path);
    }
    true
}

// Artifact names are labels, not trusted paths. Keep common portable names
// and otherwise suggest a neutral local basename; the exact label is separate.
fn filename(candidate: &str, version_id: Uuid, kind: ArtifactKind) -> String {
    let stem = candidate
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|n| n.len() == 1 && n.as_bytes()[0].is_ascii_digit());
    if !reserved
        && !candidate.starts_with('.')
        && !candidate.ends_with('.')
        && !candidate.is_empty()
        && candidate
            .bytes()
            .all(|b| matches!(b, b'.' | b'_' | b'-') || b.is_ascii_alphanumeric())
    {
        candidate.to_owned()
    } else {
        let extension = if kind == ArtifactKind::Text {
            "txt"
        } else {
            "bin"
        };
        let label = digest(&SHA256, candidate.as_bytes());
        let suffix = hex::encode(&label.as_ref()[..8]);
        format!("artifact-{version_id}-{suffix}.{extension}")
    }
}
