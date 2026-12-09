//! Artifact upload wire types, inline input validation and bounded metadata views.
use crate::config::ArtifactKind;
use std::cell::Cell;
use uuid::Uuid;
use serde::{Deserialize, Serialize};

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Deserialize, Serialize)]
pub struct NamePage {
    pub items: Vec<ArtifactName>,
    pub next_after: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Deserialize, Serialize)]
pub struct ArtifactName {
    pub name: String,
    #[serde(flatten)]
    pub current: Version,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Deserialize, Serialize)]
pub struct Version {
    pub version_id: String,
    pub version: i64,
    pub issue_version: i64,
    pub kind: ArtifactKind,
    pub content_type: Option<String>,
}

pub fn valid_artifact_name(name: &str) -> bool {
    !name.trim().is_empty() && name.len() <= 128 && !name.chars().any(char::is_control)
}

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

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Deserialize, Serialize)]
pub struct Receipt {
    pub version_id: String,
    pub version: i64,
    pub issue_version: i64,
}

pub fn valid_media_type(media: &str) -> bool {
media == media.trim()
                && media.len() <= 128
                && media.bytes().all(|b| matches!(b, b' '..=b'~'))
                && media.parse::<mime::Mime>().is_ok_and(|parsed| {
                    !parsed.type_().as_str().contains('*')
                        && !parsed.subtype().as_str().is_empty()
                        && !parsed.subtype().as_str().contains('*')
                })
}

pub fn valid_url(raw: &str, https_only: bool) -> bool {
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
        && url::Url::options()
            .syntax_violation_callback(Some(&|_| has_violation.set(true)))
            .parse(raw)
            .is_ok_and(|url| url.has_host() && !has_violation.get())
}

