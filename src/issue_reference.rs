use std::str::FromStr;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use uuid::Uuid;

use crate::client;

#[derive(Clone)]
pub(crate) enum IssueReference {
    Id(Uuid),
    Number {
        project: Option<String>,
        number: i64,
    },
}

impl FromStr for IssueReference {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        // UUID parsing also accepts 32 digits without hyphens.
        if let Ok(id) = Uuid::parse_str(value) {
            return Ok(Self::Id(id));
        }
        let invalid = "expected a positive issue number, project/number, or issue UUID";
        let (project, number) = match value.split_once('/') {
            Some((project, number)) => {
                shunt::context::validate_id(project, invalid)?;
                (Some(project), number)
            }
            None => (None, value),
        };
        if number.bytes().all(|b| b.is_ascii_digit())
            && let Ok(number) = number.parse::<i64>()
            && number > 0
        {
            return Ok(Self::Number {
                project: project.map(str::to_owned),
                number,
            });
        }
        Err(invalid)
    }
}

impl IssueReference {
    pub(crate) fn run_scoped_id(&self) -> Result<Uuid> {
        match self {
            Self::Id(id) => Ok(*id),
            Self::Number { .. } => bail!("run-scoped blocker edits require issue UUIDs"),
        }
    }
}

/// Resolve owner references through the selected server's issue collections.
pub(crate) struct ConfiguredProject<'a> {
    pub api: &'a client::Api,
    pub owner_key: &'a str,
}

#[derive(Deserialize)]
struct LookupPage {
    items: Vec<LookupIssue>,
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
struct LookupIssue {
    number: i64,
    issue_id: Uuid,
}

impl ConfiguredProject<'_> {
    pub(crate) fn resolve(&self, reference: &IssueReference) -> Result<Uuid> {
        let (project, number) = match reference {
            IssueReference::Id(id) => return Ok(*id),
            IssueReference::Number { project, number } => (project.as_deref(), *number),
        };
        let (path, scope) = match project {
            Some(project) => (
                format!("/v1/projects/{project}/issues"),
                format!("project {project}"),
            ),
            None => ("/v1/issues".into(), "the configured project".into()),
        };
        let bytes = client::request(
            self.api
                .get(&path, self.owner_key)
                .query(&[("number", number)]),
        )
        .with_context(|| format!("look up issue number {number} in {scope}"))?;
        let page: LookupPage =
            serde_json::from_slice(&bytes).context("invalid issue lookup response")?;
        match (page.items.as_slice(), page.next_cursor) {
            ([], None) => bail!("issue number {number} was not found in {scope}"),
            ([issue], None) if issue.number == number => Ok(issue.issue_id),
            _ => bail!("expected one exact result for issue number {number} in {scope}"),
        }
    }

    pub(crate) fn resolve_relation(
        &self,
        argument: &str,
        reference: &IssueReference,
    ) -> Result<Uuid> {
        let id = self
            .resolve(reference)
            .with_context(|| format!("resolve {argument}"))?;
        match reference {
            IssueReference::Number {
                project: Some(project),
                number,
            } => {
                eprintln!("Resolved {argument} issue reference {project}/{number} to {id}");
            }
            IssueReference::Number {
                project: None,
                number,
            } => {
                eprintln!("Resolved {argument} issue number {number} to {id}");
            }
            IssueReference::Id(_) => {}
        }
        Ok(id)
    }
}
