//! Match artifact gates against the current versions resolved for one issue.

use std::collections::HashMap;

use uuid::Uuid;

use crate::workflow_graph::{ArtifactKind, ArtifactRequirement};

#[derive(Debug, Clone, Copy)]
pub struct CurrentArtifactVersion<'a> {
    pub version_id: Uuid,
    pub kind: ArtifactKind,
    pub content_type: Option<&'a str>,
    pub state_entry_version: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, ts_rs::TS)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum GateStatus {
    Satisfied { version_id: Uuid },
    Missing,
    TypeMismatch,
    Stale,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, ts_rs::TS)]
pub struct GateCheck {
    pub requirement: ArtifactRequirement,
    pub current_kind: Option<ArtifactKind>,
    #[serde(flatten)]
    pub status: GateStatus,
}

/// Return one status per requirement in definition order. The caller supplies
/// only current versions keyed by exact artifact name for the same issue.
pub fn evaluate_artifact_gates(
    requirements: &[ArtifactRequirement],
    state_entry_version: i64,
    current_versions: &HashMap<&str, CurrentArtifactVersion<'_>>,
) -> Vec<GateStatus> {
    requirements
        .iter()
        .map(|requirement| {
            let Some(version) = current_versions.get(requirement.name.as_str()) else {
                return GateStatus::Missing;
            };
            let kind_matches = requirement.kind.is_none_or(|kind| kind == version.kind);
            let prefix_matches = requirement
                .content_type_prefix
                .as_ref()
                .is_none_or(|prefix| {
                    matches!(version.kind, ArtifactKind::Text | ArtifactKind::File)
                        && version
                            .content_type
                            .and_then(|content_type| content_type.get(..prefix.len()))
                            .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
                });
            if !kind_matches || !prefix_matches {
                return GateStatus::TypeMismatch;
            }
            if version.state_entry_version != Some(state_entry_version) {
                return GateStatus::Stale;
            }
            GateStatus::Satisfied {
                version_id: version.version_id,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn requirement(
        name: &str,
        kind: Option<ArtifactKind>,
        prefix: Option<&str>,
    ) -> ArtifactRequirement {
        ArtifactRequirement {
            name: name.into(),
            kind,
            content_type_prefix: prefix.map(str::to_owned),
        }
    }

    fn version(
        id: u128,
        kind: ArtifactKind,
        entry: Option<i64>,
    ) -> CurrentArtifactVersion<'static> {
        CurrentArtifactVersion {
            version_id: Uuid::from_u128(id),
            kind,
            content_type: None,
            state_entry_version: entry,
        }
    }

    #[test]
    fn pins_the_current_immutable_version_after_replacement() {
        let requirements = [requirement("Report", Some(ArtifactKind::File), None)];
        let first = version(1, ArtifactKind::File, Some(4));
        let replacement = version(2, ArtifactKind::File, Some(4));
        let mut current = HashMap::from([("Report", first)]);

        for expected in [first, replacement] {
            current.insert("Report", expected);
            assert_eq!(
                evaluate_artifact_gates(&requirements, 4, &current),
                [GateStatus::Satisfied {
                    version_id: expected.version_id
                }]
            );
        }
        current.insert("Report", version(3, ArtifactKind::Text, Some(4)));
        assert_eq!(
            evaluate_artifact_gates(&requirements, 4, &current),
            [GateStatus::TypeMismatch]
        );
    }

    #[test]
    fn returning_to_a_state_requires_a_new_attachment_or_reaffirmation() {
        let requirements = [requirement("Report", None, None)];
        let first = version(1, ArtifactKind::File, Some(4));
        let mut current = HashMap::from([("Report", first)]);

        for new_entry in [6, 9] {
            assert_eq!(
                evaluate_artifact_gates(&requirements, new_entry, &current),
                [GateStatus::Stale]
            );
        }
        current.get_mut("Report").unwrap().state_entry_version = None;
        assert_eq!(
            evaluate_artifact_gates(&requirements, 9, &current),
            [GateStatus::Stale]
        );

        let reaffirmed = version(2, ArtifactKind::File, Some(9));
        current.insert("Report", reaffirmed);
        assert_eq!(
            evaluate_artifact_gates(&requirements, 9, &current),
            [GateStatus::Satisfied {
                version_id: reaffirmed.version_id
            }]
        );
    }

    #[test]
    fn returns_independent_statuses_in_definition_order() {
        let requirements = [
            requirement("Folder", Some(ArtifactKind::Folder), None),
            requirement("Missing", None, None),
            requirement("Wrong kind", Some(ArtifactKind::File), None),
            requirement("Prior", None, None),
            requirement("PR", Some(ArtifactKind::PullRequest), None),
        ];
        let folder = version(1, ArtifactKind::Folder, Some(4));
        let pr = version(5, ArtifactKind::PullRequest, Some(4));
        let current = HashMap::from([
            ("Folder", folder),
            ("missing", version(2, ArtifactKind::Text, Some(4))),
            ("Wrong kind", version(3, ArtifactKind::Folder, Some(2))),
            ("Prior", version(4, ArtifactKind::Text, Some(2))),
            ("PR", pr),
        ]);
        assert_eq!(
            evaluate_artifact_gates(&requirements, 4, &current),
            [
                GateStatus::Satisfied {
                    version_id: folder.version_id
                },
                GateStatus::Missing,
                GateStatus::TypeMismatch,
                GateStatus::Stale,
                GateStatus::Satisfied {
                    version_id: pr.version_id
                },
            ]
        );
    }

    #[test]
    fn prefix_without_kind_still_requires_content_typed_text_or_file() {
        let requirements = [requirement("Report", None, Some("Text/"))];
        for (kind, content_type, matches) in [
            (ArtifactKind::Text, Some("text/plain; charset=utf-8"), true),
            (ArtifactKind::File, Some("TEXT/CSV"), true),
            (ArtifactKind::Text, None, false),
            (ArtifactKind::File, Some("application/json"), false),
            (ArtifactKind::File, Some("text"), false),
            (ArtifactKind::Link, Some("text/plain"), false),
            (ArtifactKind::PullRequest, None, false),
            (ArtifactKind::Folder, None, false),
        ] {
            let mut candidate = version(1, kind, Some(4));
            candidate.content_type = content_type;
            let expected = if matches {
                GateStatus::Satisfied {
                    version_id: candidate.version_id,
                }
            } else {
                GateStatus::TypeMismatch
            };
            assert_eq!(
                evaluate_artifact_gates(&requirements, 4, &HashMap::from([("Report", candidate)])),
                [expected],
                "{kind:?} {content_type:?}"
            );
        }
    }
}
