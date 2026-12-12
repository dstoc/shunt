//! Owner management of a named integration's project access.

use std::{collections::BTreeSet, fmt, str::FromStr};

use clap::{Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{client, integration_key::ActorName, issue_reference::explicit_project_id, print_json};

pub(crate) const PATH: &str = "/v1/integrations/{actor}/grant";
pub(crate) const MAX_PROJECTS: usize = 32;
pub(crate) const MAX_BODY: usize = 4096;

#[derive(
    Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize, ts_rs::TS, ValueEnum,
)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Capability {
    /// Create issues in granted projects.
    CreateIssue,
    /// Move issues without taking a configured transition.
    DirectMove,
    /// Edit issue titles, descriptions, labels and relations, and append comments.
    EditIssue,
    /// Legacy: add or remove issue blockers and duplicate links only.
    EditIssueRelations,
    /// Legacy: add and remove issue labels only.
    EditLabels,
    /// Read and edit project context.
    ManageContext,
    /// Read and edit project journals.
    ManageJournals,
    /// Park and resume issues.
    ParkIssue,
    /// Read project information.
    ReadProjects,
    /// Read issues, labels, and comments.
    ReadIssues,
    /// Watch coarse issue changes in granted projects.
    ReadActivity,
    /// Read attachment versions and contents.
    ReadArtifacts,
    /// Also attach folder snapshots to currently routed issues.
    AttachArtifacts,
    /// Read context in granted projects.
    ReadContext,
    /// Read journals in granted projects.
    ReadJournals,
    /// Read shared instance context.
    ReadSharedContext,
    /// Read shared project run metadata and claim outcomes.
    ReadRuns,
    /// Read numeric counters for settled runs in granted projects.
    ReadUsage,
    /// Approve or reject quarantined issues.
    ReviewProposals,
    /// Read shared workflow definitions.
    ReadWorkflows,
    /// Read, create, edit, and retire shared workflow definitions.
    ManageWorkflows,
    /// Inspect and update the instance routing policy.
    ManageRoutingPolicy,
}

impl Capability {
    pub(crate) fn allows(self, grants: &Capabilities) -> bool {
        grants.contains(&self)
            || (matches!(self, Self::EditLabels | Self::EditIssueRelations)
                && grants.contains(&Self::EditIssue))
    }
}

pub(crate) type Capabilities = BTreeSet<Capability>;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "String", into = "String")]
pub(crate) struct GrantVersion {
    pub binding: Uuid,
    pub generation: i64,
    pub grant_id: Option<Uuid>,
}

impl fmt::Display for GrantVersion {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "v1.{}.{}.", self.binding, self.generation)?;
        match self.grant_id {
            Some(id) => write!(out, "{id}"),
            None => out.write_str("-"),
        }
    }
}

impl FromStr for GrantVersion {
    type Err = &'static str;

    fn from_str(encoded: &str) -> Result<Self, Self::Err> {
        const INVALID: &str = "invalid grant version; copy the version from integration grant show";
        // Prefix, two hyphenated UUIDs, separators, and an i64 decimal.
        if encoded.len() > 96 {
            return Err(INVALID);
        }
        let mut parts = encoded.split('.');
        let (Some("v1"), Some(binding), Some(generation), Some(grant_id), None) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            return Err(INVALID);
        };
        let version = Self {
            binding: binding.parse().map_err(|_| INVALID)?,
            generation: generation.parse().map_err(|_| INVALID)?,
            grant_id: if grant_id == "-" {
                None
            } else {
                Some(grant_id.parse().map_err(|_| INVALID)?)
            },
        };
        if version.generation < 0
            || (version.generation == 0) != version.grant_id.is_none()
            || version.to_string() != encoded
        {
            return Err(INVALID);
        }
        Ok(version)
    }
}

impl TryFrom<String> for GrantVersion {
    type Error = &'static str;

    fn try_from(encoded: String) -> Result<Self, Self::Error> {
        encoded.parse()
    }
}

impl From<GrantVersion> for String {
    fn from(version: GrantVersion) -> Self {
        version.to_string()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Scope {
    None,
    NoProjects,
    Selected,
    All,
    Revoked,
}

#[derive(Debug, Eq, PartialEq, Serialize, ts_rs::TS)]
pub(crate) struct GrantView {
    pub scope: Scope,
    pub project_ids: Vec<String>,
    pub capabilities: Capabilities,
    #[ts(type = "string")]
    pub version: GrantVersion,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Update {
    pub expected: GrantVersion,
    pub grant: DesiredGrant,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "scope", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum DesiredGrant {
    NoProjects {
        #[serde(default)]
        capabilities: Capabilities,
    },
    Selected {
        project_ids: Vec<String>,
        #[serde(default)]
        capabilities: Capabilities,
    },
    All {
        #[serde(default)]
        capabilities: Capabilities,
    },
    Revoked {},
}

#[derive(Subcommand)]
pub(crate) enum Command {
    /// List enrolled integration identities (instance owner only).
    List {
        /// Continue after the actor name returned as next_after.
        #[arg(long)]
        after: Option<ActorName>,
    },
    /// Manage credentials for a named external actor.
    Key {
        #[command(subcommand)]
        command: crate::integration_key::Command,
    },
    /// Manage access for a named external actor.
    Grant {
        #[command(subcommand)]
        command: Grant,
    },
}

#[derive(Subcommand)]
pub(crate) enum Grant {
    /// Show access and its current version.
    Show {
        /// External actor name.
        actor: ActorName,
    },
    /// Replace access.
    Set {
        /// External actor name.
        actor: ActorName,
        /// Project IDs.
        #[arg(required_unless_present_any = ["all", "no_projects"], conflicts_with_all = ["all", "no_projects"], num_args = 1..=MAX_PROJECTS)]
        projects: Vec<String>,
        /// Grant access to all projects, including future projects.
        #[arg(long)]
        all: bool,
        /// Grant no project access.
        #[arg(long, conflicts_with = "all")]
        no_projects: bool,
        /// Additional access to grant. Repeat to include multiple capabilities.
        #[arg(long = "capability", value_enum)]
        capabilities: Vec<Capability>,
        /// Version token from integration grant show.
        #[arg(long)]
        base_version: GrantVersion,
    },
    /// Revoke access.
    Revoke {
        /// External actor name.
        actor: ActorName,
        /// Version token from integration grant show.
        #[arg(long)]
        base_version: GrantVersion,
    },
}

impl Command {
    pub(crate) fn run(self, endpoint: &str) -> anyhow::Result<()> {
        use reqwest::Method;

        let api = client::Api::new(endpoint)?;
        let key = crate::api_key::read()?;
        let command = match self {
            Self::List { after } => return crate::integration_key::list(&api, &key, after),
            Self::Grant { command } => command,
            Self::Key { command } => return command.run(endpoint),
        };
        let (actor, update) = match command {
            Grant::Show { actor } => (actor, None),
            Grant::Set {
                actor,
                projects,
                all,
                no_projects,
                capabilities,
                base_version,
            } => {
                let capabilities = capabilities.into_iter().collect();
                let grant = if all {
                    DesiredGrant::All { capabilities }
                } else if no_projects {
                    DesiredGrant::NoProjects { capabilities }
                } else {
                    for id in &projects {
                        explicit_project_id(id)?;
                    }
                    DesiredGrant::Selected {
                        project_ids: projects,
                        capabilities,
                    }
                };
                (
                    actor,
                    Some(Update {
                        expected: base_version,
                        grant,
                    }),
                )
            }
            Grant::Revoke {
                actor,
                base_version,
            } => (
                actor,
                Some(Update {
                    expected: base_version,
                    grant: DesiredGrant::Revoked {},
                }),
            ),
        };
        let path = PATH.replace("{actor}", actor.as_str());
        let request = match update {
            None => api.get(&path, &key),
            Some(update) => api.request(Method::PUT, &path, &key).json(&update),
        };
        print_json(&client::request_bounded(request, MAX_BODY as u64)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grant_version_is_one_canonical_lossless_token() {
        let binding = Uuid::parse_str("06a301be-af70-46dd-827f-c310c6cf5044").unwrap();
        let grant_id = Uuid::parse_str("c5edb15d-4d40-4252-a945-fe64a4ebf971").unwrap();
        for (generation, grant_id) in [(0, None), (1, Some(grant_id)), (i64::MAX, Some(grant_id))] {
            let version = GrantVersion {
                binding,
                generation,
                grant_id,
            };
            let token = version.to_string();
            assert_eq!(token.parse::<GrantVersion>(), Ok(version));
            let wire = serde_json::to_value(version).unwrap();
            assert_eq!(wire, token);
            assert_eq!(
                serde_json::from_value::<GrantVersion>(wire).unwrap(),
                version
            );
        }
        for bad in [
            format!("v2.{binding}.1.{grant_id}"),
            format!("v1.{binding}.0.{grant_id}"),
            format!("v1.{binding}.1.-"),
            format!("v1.{binding}.-1.{grant_id}"),
            format!("v1.{binding}.+1.{grant_id}"),
            format!("v1.{binding}.01.{grant_id}"),
            format!("v1.{}.1.{grant_id}", binding.simple()),
            format!("v1.{binding}.1.{grant_id}."),
            format!("v1.{binding}.1.{}", grant_id.to_string().to_uppercase()),
            "x".repeat(97),
        ] {
            assert!(bad.parse::<GrantVersion>().is_err(), "{bad}");
            assert!(serde_json::from_value::<GrantVersion>(serde_json::json!(bad)).is_err());
        }
    }

    #[test]
    fn grant_capabilities_are_an_exhaustive_set() {
        let grant: DesiredGrant = serde_json::from_str(
            r#"{"scope":"all","capabilities":["review-proposals","create-issue","edit-labels","edit-issue","review-proposals"]}"#,
        ).unwrap();
        assert_eq!(
            serde_json::to_value(grant).unwrap(),
            serde_json::json!({"scope":"all","capabilities":["create-issue","edit-issue","edit-labels","review-proposals"]}),
        );
        let grant: DesiredGrant = serde_json::from_str(r#"{"scope":"all"}"#).unwrap();
        assert_eq!(
            serde_json::to_value(grant).unwrap(),
            serde_json::json!({"scope":"all","capabilities":[]}),
        );
        for invalid in [
            r#"{"scope":"all","capabilities":["invalid"]}"#,
            r#"{"scope":"all","create_issue":true}"#,
            r#"{"scope":"revoked","capabilities":["create-issue"]}"#,
        ] {
            assert!(serde_json::from_str::<DesiredGrant>(invalid).is_err());
        }
    }
}
