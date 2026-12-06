use std::str::FromStr;

use anyhow::{Context, Result, bail, ensure};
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
    pub(crate) fn format_number(project: &str, number: i64) -> String {
        format!("{project}/{number}")
    }

    pub(crate) fn relation_path_operand(&self) -> (String, Option<&str>) {
        match self {
            Self::Id(id) => (id.to_string(), None),
            Self::Number { project, number } => (number.to_string(), project.as_deref()),
        }
    }

    pub(crate) fn wire_reference(&self) -> String {
        match self {
            Self::Id(id) => id.to_string(),
            Self::Number {
                project: Some(project),
                number,
            } => Self::format_number(project, *number),
            Self::Number {
                project: None,
                number,
            } => number.to_string(),
        }
    }
}

pub(crate) fn resolve_agent_issue(
    api: &client::Api,
    key: &str,
    (run, execution): (Uuid, Uuid),
    reference: &IssueReference,
) -> Result<Uuid> {
    if let IssueReference::Id(id) = reference {
        return Ok(*id);
    }
    let bytes = client::request_bounded(
        api.get(&format!("/v1/agents/{run}/issues/resolve"), key)
            .query(&[
                ("execution_id", execution.to_string()),
                ("reference", reference.wire_reference()),
            ]),
        128,
    )?;
    Ok(serde_json::from_slice(&bytes)?)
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

pub(crate) fn explicit_project_id(id: &str) -> Result<&str> {
    shunt::context::validate_id(id, "invalid project ID").map_err(anyhow::Error::msg)?;
    ensure!(
        id != crate::store::AUTO_PROJECT_ID,
        "project ID auto is reserved for authenticated runs"
    );
    Ok(id)
}

fn environment_project() -> Result<Option<String>> {
    match std::env::var("SHUNT_PROJECT") {
        Ok(id) => Ok(Some(id)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => bail!("SHUNT_PROJECT must be UTF-8"),
    }
}

impl ConfiguredProject<'_> {
    pub(crate) fn owner_collection_path(&self, selector: Option<&str>) -> Result<String> {
        let id = self.resolve_owner_project(selector)?;
        Ok(format!("/v1/projects/{id}/issues"))
    }

    pub(crate) fn resolve_owner_project(&self, selector: Option<&str>) -> Result<String> {
        let id = match selector {
            Some(id) => id.to_owned(),
            None => environment_project()?.context("provide a project ID or set SHUNT_PROJECT")?,
        };
        explicit_project_id(&id)?;
        Ok(id)
    }

    pub(crate) fn owner_show_path(
        &self,
        reference: &IssueReference,
        selector: Option<&str>,
    ) -> Result<String> {
        match reference {
            IssueReference::Id(id) => match selector {
                Some(project) => Ok(format!(
                    "{}/{id}",
                    self.owner_collection_path(Some(project))?
                )),
                None => Ok(format!("/v1/issues/{id}")),
            },
            IssueReference::Number { project, number } => {
                let path = self.owner_collection_path(project.as_deref().or(selector))?;
                Ok(format!("{path}/{number}"))
            }
        }
    }

    pub(crate) fn owner_issue_path(&self, reference: &IssueReference) -> Result<String> {
        match reference {
            IssueReference::Id(id) => Ok(format!("/v1/issues/{id}")),
            IssueReference::Number { project, number } => {
                let (collection, id) = self.resolve_owner_number(project.as_deref(), *number)?;
                Ok(format!("{collection}/{id}"))
            }
        }
    }

    fn resolve_owner_number(&self, selector: Option<&str>, number: i64) -> Result<(String, Uuid)> {
        let id = self.resolve_owner_project(selector)?;
        let path = format!("/v1/projects/{id}/issues");
        let id = self.lookup_number(&path, Some(&id), number)?;
        Ok((path, id))
    }

    fn lookup_number(&self, path: &str, project: Option<&str>, number: i64) -> Result<Uuid> {
        let scope = match project {
            Some(project) => format!("project {project:?}"),
            None => "the configured project".into(),
        };
        let bytes = client::request_bounded(
            self.api
                .get(path, self.owner_key)
                .query(&[("number", number)]),
            64 * 1024,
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

    /// Pair a numeric relation operand with an explicit project without a lookup.
    pub(crate) fn owner_relation_operand(
        &self,
        reference: &IssueReference,
    ) -> Result<(String, Option<String>)> {
        match reference {
            IssueReference::Id(id) => Ok((id.to_string(), None)),
            IssueReference::Number { project, number } => Ok((
                number.to_string(),
                Some(self.resolve_owner_project(project.as_deref())?),
            )),
        }
    }
}
