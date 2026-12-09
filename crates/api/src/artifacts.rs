//! Artifact metadata. Content and folder manifests are not part of these views.
use crate::config::ArtifactKind;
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
