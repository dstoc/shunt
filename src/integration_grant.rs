//! Owner management of a named integration's project access.

use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{client, integration_key::ActorName, issue_reference::explicit_project_id, print_json};

pub(crate) const PATH: &str = "/v1/integrations/{actor}/grant";
pub(crate) const MAX_PROJECTS: usize = 32;
pub(crate) const MAX_BODY: usize = 4096;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, ts_rs::TS)]
#[serde(deny_unknown_fields)]
pub(crate) struct GrantVersion {
    pub binding: Uuid,
    pub generation: i64,
    // Require the field even when it is explicitly null.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub grant_id: Option<Uuid>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Scope {
    None,
    Selected,
    All,
    Revoked,
}

#[derive(Debug, Eq, PartialEq, Serialize, ts_rs::TS)]
pub(crate) struct GrantView {
    pub scope: Scope,
    pub project_ids: Vec<String>,
    pub direct_move: bool,
    pub create_issue: bool,
    pub review_proposals: bool,
    pub edit_context: bool,
    pub edit_journal: bool,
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
    Selected {
        project_ids: Vec<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        direct_move: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        create_issue: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        review_proposals: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        edit_context: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        edit_journal: bool,
    },
    All {
        #[serde(default, skip_serializing_if = "is_false")]
        direct_move: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        create_issue: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        review_proposals: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        edit_context: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        edit_journal: bool,
    },
    Revoked {},
}

fn is_false(value: &bool) -> bool {
    !value
}

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Manage credentials for a named external actor.
    Key {
        #[command(subcommand)]
        command: crate::integration_key::Command,
    },
    /// Manage explicit project access for a named external actor.
    Grant {
        #[command(subcommand)]
        command: Grant,
    },
}

#[derive(Subcommand)]
pub(crate) enum Grant {
    /// Show explicit project access and its current version.
    Show {
        /// External actor name.
        actor: ActorName,
    },
    /// Replace explicit project access.
    Set {
        /// External actor name.
        actor: ActorName,
        /// Project IDs.
        #[arg(required_unless_present = "all", conflicts_with = "all", num_args = 1..=MAX_PROJECTS)]
        projects: Vec<String>,
        /// Grant access to all projects, including future projects.
        #[arg(long)]
        all: bool,
        /// Allow direct moves in the granted projects.
        #[arg(long)]
        direct_move: bool,
        /// Allow issue creation in the granted projects.
        #[arg(long)]
        create_issue: bool,
        /// Allow approval and rejection of quarantined issues.
        #[arg(long)]
        review_proposals: bool,
        /// Allow reading and editing context in the granted projects.
        #[arg(long)]
        edit_context: bool,
        /// Allow reading and editing journals in the granted projects.
        #[arg(long)]
        edit_journal: bool,
        #[command(flatten)]
        base: Observed,
    },
    /// Revoke explicit project access.
    Revoke {
        /// External actor name.
        actor: ActorName,
        #[command(flatten)]
        base: Observed,
    },
}

#[derive(Args)]
pub(crate) struct Observed {
    /// Binding from integration grant show.
    #[arg(long)]
    base_binding: Uuid,
    /// Generation from integration grant show.
    #[arg(long)]
    base_generation: i64,
    /// Grant UUID from integration grant show, or "none" for null.
    #[arg(long, value_name = "UUID|none", value_parser = parse_grant_id)]
    base_grant_id: BaseGrantId,
}

#[derive(Clone)]
struct BaseGrantId(Option<Uuid>);

fn parse_grant_id(value: &str) -> Result<BaseGrantId, String> {
    if value == "none" {
        return Ok(BaseGrantId(None));
    }
    let id = Uuid::parse_str(value).map_err(|_| "expected a grant UUID or none".to_owned())?;
    Ok(BaseGrantId(Some(id)))
}

impl From<Observed> for GrantVersion {
    fn from(base: Observed) -> Self {
        Self {
            binding: base.base_binding,
            generation: base.base_generation,
            grant_id: base.base_grant_id.0,
        }
    }
}

impl Command {
    pub(crate) fn run(self, endpoint: &str) -> anyhow::Result<()> {
        use reqwest::Method;

        let api = client::Api::new(endpoint)?;
        let key = crate::api_key::read()?;
        let command = match self {
            Self::Grant { command } => command,
            Self::Key { command } => return command.run(endpoint),
        };
        let (actor, update) = match command {
            Grant::Show { actor } => (actor, None),
            Grant::Set {
                actor,
                projects,
                all,
                direct_move,
                create_issue,
                review_proposals,
                edit_context,
                edit_journal,
                base,
            } => {
                let grant = if all {
                    DesiredGrant::All {
                        direct_move,
                        create_issue,
                        review_proposals,
                        edit_context,
                        edit_journal,
                    }
                } else {
                    for id in &projects {
                        explicit_project_id(id)?;
                    }
                    let project_ids = projects;
                    DesiredGrant::Selected {
                        project_ids,
                        direct_move,
                        create_issue,
                        review_proposals,
                        edit_context,
                        edit_journal,
                    }
                };
                (
                    actor,
                    Some(Update {
                        expected: base.into(),
                        grant,
                    }),
                )
            }
            Grant::Revoke { actor, base } => (
                actor,
                Some(Update {
                    expected: base.into(),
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
