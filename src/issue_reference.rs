use std::str::FromStr;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use uuid::Uuid;

use crate::{client, project_pause::ProjectRecord};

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
        let (project, number) = match value.rsplit_once('/') {
            Some(("", _)) => return Err(invalid),
            Some((project, number)) => (Some(project), number),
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
    pub(crate) fn format_number(project: Option<&str>, number: i64) -> String {
        match project {
            Some(project) => format!("{project}/{number}"),
            None => number.to_string(),
        }
    }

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
struct ProjectIdentity {
    project_id: String,
    name: String,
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

pub(crate) fn select_project_id<'a>(
    selector: &str,
    projects: &[(&'a str, &str)],
) -> Option<&'a str> {
    projects
        .iter()
        .find(|(id, _)| *id == selector)
        .or_else(|| projects.iter().find(|(_, name)| *name == selector))
        .map(|(id, _)| *id)
}

impl ConfiguredProject<'_> {
    pub(crate) fn collection_path(&self, selector: Option<&str>) -> Result<String> {
        let Some(selector) = selector else {
            return Ok("/v1/issues".into());
        };
        let response = client::request_bounded(
            self.api.get(crate::project_pause::PATH, self.owner_key),
            4096,
        )
        .context("read the configured project")?;
        let project: ProjectIdentity =
            serde_json::from_slice(&response).context("invalid project metadata")?;
        let id = select_project_id(selector, &[(&project.project_id, &project.name)])
            .with_context(|| format!("unknown project {selector:?}"))?;
        shunt::context::validate_id(id, "invalid project ID in metadata")
            .map_err(anyhow::Error::msg)?;
        Ok(format!("/v1/projects/{id}/issues"))
    }

    pub(crate) fn owner_collection_path(&self, selector: Option<&str>) -> Result<String> {
        Ok(self.owner_collection(selector)?.0)
    }

    pub(crate) fn owner_collection(
        &self,
        selector: Option<&str>,
    ) -> Result<(String, Option<ProjectRecord>)> {
        let project = selector
            .map(|selector| self.owner_project(selector))
            .transpose()?;
        let path = match &project {
            Some(project) => format!("/v1/projects/{}/issues", project.id),
            None => "/v1/issues".into(),
        };
        Ok((path, project))
    }

    pub(crate) fn resolve_owner_project(&self, selector: &str) -> Result<String> {
        Ok(self.owner_project(selector)?.id)
    }

    fn owner_project(&self, selector: &str) -> Result<ProjectRecord> {
        let response = client::request_bounded(
            self.api
                .get(crate::project_pause::PROJECTS, self.owner_key)
                .query(&[("selector", selector)]),
            16 * 1024,
        )
        .context("select the owner project")?;
        let page: crate::project_pause::ProjectPage =
            serde_json::from_slice(&response).context("invalid project selection response")?;
        let projects: Vec<_> = page
            .items
            .iter()
            .map(|item| (item.id.as_str(), item.name.as_str()))
            .collect();
        let id = select_project_id(selector, &projects)
            .with_context(|| format!("unknown project {selector:?}"))?
            .to_owned();
        shunt::context::validate_id(&id, "invalid project ID in metadata")
            .map_err(anyhow::Error::msg)?;
        page.items
            .into_iter()
            .find(|item| item.id == id)
            .context("invalid project selection response")
    }

    pub(crate) fn owner_issue_path(&self, reference: &IssueReference) -> Result<String> {
        match reference {
            IssueReference::Number {
                project: Some(selector),
                number,
            } => {
                let path = self.owner_collection_path(Some(selector))?;
                let id = self.lookup_number(&path, Some(selector), *number)?;
                Ok(format!("{path}/{id}"))
            }
            reference => Ok(format!("/v1/issues/{}", self.resolve(reference)?)),
        }
    }

    pub(crate) fn resolve(&self, reference: &IssueReference) -> Result<Uuid> {
        let (project, number) = match reference {
            IssueReference::Id(id) => return Ok(*id),
            IssueReference::Number { project, number } => (project.as_deref(), *number),
        };
        let path = self.collection_path(project)?;
        self.lookup_number(&path, project, number)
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

    pub(crate) fn resolve_create_relation(
        &self,
        argument: &str,
        reference: &IssueReference,
        collection: &str,
    ) -> Result<Uuid> {
        let result = (|| match reference {
            IssueReference::Id(id) => {
                let status = self
                    .api
                    .get(&format!("{collection}/{id}"), self.owner_key)
                    .timeout(Duration::from_secs(10))
                    .send()?
                    .status();
                ensure!(
                    status.is_success(),
                    "Shunt request rejected (HTTP {})",
                    status.as_u16()
                );
                Ok(*id)
            }
            IssueReference::Number { project, number } => {
                if let Some(selector) = project {
                    let selected = self.owner_collection_path(Some(selector))?;
                    let target = if collection == "/v1/issues" {
                        "/v1/projects/default/issues"
                    } else {
                        collection
                    };
                    if selected != target {
                        bail!("relation target belongs to a different project");
                    }
                }
                self.lookup_number(collection, project.as_deref(), *number)
            }
        })();
        let id = result.with_context(|| format!("resolve {argument}"))?;
        log_relation(argument, reference, id);
        Ok(id)
    }

    pub(crate) fn resolve_relation(
        &self,
        argument: &str,
        reference: &IssueReference,
    ) -> Result<Uuid> {
        let id = self
            .resolve(reference)
            .with_context(|| format!("resolve {argument}"))?;
        log_relation(argument, reference, id);
        Ok(id)
    }

    pub(crate) fn resolve_blocker_relation(
        &self,
        argument: &str,
        reference: &IssueReference,
    ) -> Result<Uuid> {
        let id = match reference {
            IssueReference::Number {
                project: Some(selector),
                number,
            } => {
                let path = self.owner_collection_path(Some(selector))?;
                self.lookup_number(&path, Some(selector), *number)
            }
            reference => self.resolve(reference),
        }
        .with_context(|| format!("resolve {argument}"))?;
        log_relation(argument, reference, id);
        Ok(id)
    }
}

fn log_relation(argument: &str, reference: &IssueReference, id: Uuid) {
    match reference {
        IssueReference::Number {
            project: Some(project),
            number,
        } => {
            eprintln!(
                "Resolved {argument} issue reference {} to {id}",
                IssueReference::format_number(Some(project), *number).escape_debug()
            );
        }
        IssueReference::Number {
            project: None,
            number,
        } => {
            eprintln!("Resolved {argument} issue number {number} to {id}");
        }
        IssueReference::Id(_) => {}
    }
}
