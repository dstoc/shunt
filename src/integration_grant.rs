//! Owner management of the configured integration's project access.

use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{client, issue_reference::ConfiguredProject, print_json};

pub(crate) const PATH: &str = "/v1/integration/grant";
pub(crate) const MAX_PROJECTS: usize = 32;
pub(crate) const MAX_BODY: usize = 4096;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, ts_rs::TS)]
#[serde(deny_unknown_fields)]
pub(crate) struct GrantVersion {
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
    Selected { project_ids: Vec<String> },
    All {},
    Revoked {},
}

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Manage the configured integration credential.
    Key {
        #[command(subcommand)]
        command: crate::integration_key::Command,
    },
    /// Manage explicit project access for the configured integration.
    Grant {
        #[command(subcommand)]
        command: Grant,
    },
}

#[derive(Subcommand)]
pub(crate) enum Grant {
    /// Show explicit project access and its current version.
    Show,
    /// Replace explicit project access.
    Set {
        /// Exact project names or IDs.
        #[arg(required_unless_present = "all", conflicts_with = "all", num_args = 1..=MAX_PROJECTS)]
        projects: Vec<String>,
        /// Grant access to all projects, including future projects.
        #[arg(long)]
        all: bool,
        #[command(flatten)]
        base: Observed,
    },
    /// Revoke explicit project access.
    Revoke {
        #[command(flatten)]
        base: Observed,
    },
}

#[derive(Args)]
pub(crate) struct Observed {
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
        let request = match command {
            Grant::Show => api.get(PATH, &key),
            Grant::Set {
                projects,
                all,
                base,
            } => {
                let grant = if all {
                    DesiredGrant::All {}
                } else {
                    let lookup = ConfiguredProject {
                        api: &api,
                        owner_key: &key,
                    };
                    let project_ids = projects
                        .iter()
                        .map(|selector| lookup.resolve_owner_project(Some(selector)))
                        .collect::<anyhow::Result<_>>()?;
                    DesiredGrant::Selected { project_ids }
                };
                api.request(Method::PUT, PATH, &key).json(&Update {
                    expected: base.into(),
                    grant,
                })
            }
            Grant::Revoke { base } => api.request(Method::PUT, PATH, &key).json(&Update {
                expected: base.into(),
                grant: DesiredGrant::Revoked {},
            }),
        };
        print_json(&client::request_bounded(request, MAX_BODY as u64)?)
    }
}
