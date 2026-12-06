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
    pub(crate) fn format_number(project: &str, number: i64) -> String {
        format!("{project}/{number}")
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

fn environment_project(key: &str) -> Result<Option<String>> {
    if crate::api_key::Kind::of(key) != Some(crate::api_key::Kind::Owner) {
        return Ok(None);
    }
    match std::env::var("SHUNT_PROJECT") {
        Ok(selector) => {
            ensure!(
                !selector.is_empty(),
                "SHUNT_PROJECT must be a nonempty project ID or name"
            );
            Ok(Some(selector))
        }
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => bail!("SHUNT_PROJECT must be UTF-8"),
    }
}

impl ConfiguredProject<'_> {
    pub(crate) fn owner_collection_path(&self, selector: Option<&str>) -> Result<String> {
        Ok(self.owner_collection(selector)?.0)
    }

    pub(crate) fn owner_collection(
        &self,
        selector: Option<&str>,
    ) -> Result<(String, ProjectRecord)> {
        let project = self.owner_project(selector)?;
        let path = format!("/v1/projects/{}/issues", project.id);
        Ok((path, project))
    }

    pub(crate) fn resolve_owner_project(&self, selector: Option<&str>) -> Result<String> {
        Ok(self.owner_project(selector)?.id)
    }

    fn owner_project(&self, selector: Option<&str>) -> Result<ProjectRecord> {
        let from_environment = if selector.is_none() {
            environment_project(self.owner_key)?
        } else {
            None
        };
        let selector = selector.or(from_environment.as_deref());
        let request = self.api.get(crate::project_pause::PROJECTS, self.owner_key);
        let request = match selector {
            Some(selector) => request.query(&[("selector", selector)]),
            None => request,
        };
        let response = client::request_bounded(request, 256 * 1024)
            .context("read the owner project registry")?;
        let mut page: crate::project_pause::ProjectPage =
            serde_json::from_slice(&response).context("invalid project selection response")?;
        let project = match selector {
            Some(selector) => {
                ensure!(
                    page.next_after.is_none(),
                    "incomplete project selection response"
                );
                let projects: Vec<_> = page
                    .items
                    .iter()
                    .map(|item| (item.id.as_str(), item.name.as_str()))
                    .collect();
                let id = select_project_id(selector, &projects)
                    .with_context(|| format!("unknown project {selector:?}"))?
                    .to_owned();
                page.items
                    .into_iter()
                    .find(|item| item.id == id)
                    .context("invalid project selection response")?
            }
            None => match (page.items.len(), page.next_after) {
                (1, None) => page
                    .items
                    .pop()
                    .context("invalid project selection response")?,
                (0, None) => {
                    bail!("no accessible projects. Use shunt project list to check access")
                }
                _ => bail!(
                    "multiple accessible projects. Set SHUNT_PROJECT or choose a project explicitly"
                ),
            },
        };
        shunt::context::validate_id(&project.id, "invalid project ID in metadata")
            .map_err(anyhow::Error::msg)?;
        Ok(project)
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
        let (path, selected) = self.owner_collection(selector)?;
        let id = self.lookup_number(&path, Some(&selected.id), number)?;
        Ok((path, id))
    }

    pub(crate) fn resolve_owner_issue(&self, reference: &IssueReference) -> Result<Uuid> {
        match reference {
            IssueReference::Id(id) => Ok(*id),
            IssueReference::Number { project, number } => {
                Ok(self.resolve_owner_number(project.as_deref(), *number)?.1)
            }
        }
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
                    if selected != collection {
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

    pub(crate) fn resolve_duplicate_relation(
        &self,
        argument: &str,
        reference: &IssueReference,
        selected_collection: &mut Option<String>,
    ) -> Result<Uuid> {
        let mut resolve = || -> Result<Uuid> {
            let (project, number) = match reference {
                IssueReference::Id(id) => return Ok(*id),
                IssueReference::Number { project, number } => (project, number),
            };
            let (collection, selected) = self.owner_collection(project.as_deref())?;
            if let Some(previous) = selected_collection {
                ensure!(
                    *previous == collection,
                    "duplicate references must use the same project"
                );
            }
            let id = self.lookup_number(&collection, Some(&selected.id), *number)?;
            *selected_collection = Some(collection);
            Ok(id)
        };
        let id = resolve().with_context(|| format!("resolve {argument}"))?;
        log_relation(argument, reference, id);
        Ok(id)
    }

    pub(crate) fn resolve_blocker_relation(
        &self,
        argument: &str,
        reference: &IssueReference,
    ) -> Result<Uuid> {
        let id = self
            .resolve_owner_issue(reference)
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
                IssueReference::format_number(project, *number).escape_debug()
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
