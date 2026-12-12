use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ring::digest::{SHA256, digest};
use shunt_api::{
    artifacts::{LIMIT, Receipt, Upload, valid_media_type, valid_url},
    config::ArtifactKind,
};
use uuid::Uuid;

pub(super) const TOOL: &str = "attach_issue_artifact";
const UNKNOWN: &str = "Attachment outcome unknown. Repeat only the original request ID, name, version and exact content to recover its receipt.";
const FRAME: usize = 6 * LIMIT + 2 * 1024;
const _: () = assert!(FRAME <= crate::api::knowledge::MAX_CONTEXT_FRAME);
pub(crate) fn large_frame_limit(name: &str) -> Option<usize> {
    (name == TOOL).then_some(FRAME)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    project: String,
    issue: String,
    name: String,
    request_id: Uuid,
    base_version: i64,
    artifact: Inline,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Inline {
    File {
        content_base64: String,
        content_type: Option<String>,
    },
    Text {
        text: String,
        content_type: Option<String>,
    },
    Link {
        url: String,
    },
    PullRequest {
        url: String,
    },
}

impl Api {
    pub(super) async fn attach_inline(&self, args: Value) -> Result<Value> {
        let Args {
            project,
            issue,
            name,
            request_id,
            base_version,
            artifact,
        } = parse(args)?;
        let path = format!("{}/artifacts", self.issue(&project, &issue)?);
        ensure!(valid_artifact_name(&name), "invalid artifact name");
        ensure!(
            base_version > 0,
            "expected a positive observed issue version"
        );
        let (kind, bytes, content_type) = match artifact {
            Inline::File {
                content_base64,
                content_type,
            } => {
                ensure!(
                    content_base64.len() <= LIMIT.div_ceil(3) * 4,
                    "inline artifact exceeds 64 KiB"
                );
                let bytes = STANDARD
                    .decode(content_base64)
                    .map_err(|_| anyhow::anyhow!("invalid base64 file"))?;
                (ArtifactKind::File, bytes, content_type)
            }
            Inline::Text { text, content_type } => {
                (ArtifactKind::Text, text.into_bytes(), content_type)
            }
            Inline::Link { url } => (ArtifactKind::Link, url.into_bytes(), None),
            Inline::PullRequest { url } => (ArtifactKind::PullRequest, url.into_bytes(), None),
        };
        ensure!(
            content_type.as_deref().is_none_or(valid_media_type),
            "invalid artifact content type"
        );
        ensure!(bytes.len() <= LIMIT, "inline artifact exceeds 64 KiB");
        if matches!(kind, ArtifactKind::Link | ArtifactKind::PullRequest) {
            ensure!(
                valid_url(
                    std::str::from_utf8(&bytes)?,
                    kind == ArtifactKind::PullRequest
                ),
                "invalid artifact URL"
            );
        }
        let query = Upload {
            name,
            request_id,
            base_version,
            sha256: hex::encode(digest(&SHA256, &bytes)),
            kind,
            content_type,
            project: None,
        };
        let response = self
            .request(Method::POST, path)
            .query(&query)
            .body(bytes)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!(UNKNOWN))?;
        let status = response.status();
        if status == reqwest::StatusCode::CONFLICT {
            anyhow::bail!(
                "Shunt rejected the attachment (HTTP 409). Inspect the current issue before deciding on a new write; never change the base version on a replay."
            );
        }
        ensure!(!status.is_server_error(), "{UNKNOWN}");
        ensure!(
            status.is_success(),
            "Shunt rejected the attachment (HTTP {})",
            status.as_u16()
        );
        let raw = super::super::read_json(response)
            .await
            .map_err(|_| anyhow::anyhow!(UNKNOWN))?;
        let receipt = Receipt::deserialize(raw).map_err(|_| anyhow::anyhow!(UNKNOWN))?;
        ensure!(
            Uuid::parse_str(&receipt.version_id)
                .is_ok_and(|id| !id.is_nil() && id.to_string() == receipt.version_id)
                && receipt.version > 0
                && base_version.checked_add(1) == Some(receipt.issue_version),
            "{UNKNOWN}"
        );
        Ok(serde_json::to_value(receipt)?)
    }
}

pub(super) fn tool_definition() -> Value {
    let data = json!({"type":"string","maxLength":LIMIT,"description":"Exact UTF-8 content, at most 64 KiB."});
    let shape = |kind: &str, key: &str| {
        let mut props = json!({"kind":{"type":"string","const":kind},(key):data});
        if kind == "file" {
            props[key] = json!({"type":"string","maxLength":LIMIT.div_ceil(3)*4,"description":"Standard base64 for up to 64 KiB of file bytes."});
            props["content_type"] = json!({"type":"string","maxLength":128,"description":"Optional concrete media type."});
        } else if kind == "text" {
            props["content_type"] = json!({"type":"string","maxLength":128,"description":"Optional concrete media type. Defaults to text/plain."});
        }
        schema(props, &["kind", key])
    };
    tool(
        TOOL,
        "Attach a new immutable named version of inline file bytes, text, a link, or an HTTPS pull request URL. URLs are not fetched. Requires a current actionable route in a granted project. For an uncertain result, reuse exactly the original request and ID.",
        schema(
            json!({
                "project":{"type":"string"},"issue":{"type":"string","description":"Issue number as a string, or UUID."},
                "name":{"type":"string","minLength":1,"maxLength":128},"base_version":{"type":"integer","minimum":1},
                "request_id":crate::api::request_id_schema(),"artifact":{"oneOf":[shape("file","content_base64"),shape("text","text"),shape("link","url"),shape("pull_request","url")]}
            }),
            &["project", "issue", "name", "base_version", "artifact"],
        ),
        false,
    )
}
