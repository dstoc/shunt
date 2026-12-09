use std::str::FromStr;

use anyhow::{Context, Result, bail, ensure};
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
        let invalid = "expected a positive issue number, instance/project/number, project/number, or issue UUID";
        let (project, number) = match value.rsplit_once('/') {
            Some((project, number)) => {
                if project.contains('/') {
                    project_scope(project).map_err(|_| invalid)?;
                } else {
                    shunt::context::validate_id(project, invalid)?;
                }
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

/// Carry explicit instance assertions with one run request. Project and issue
/// authorization are still checked by the endpoint against the admitted run.
#[derive(Default)]
pub(crate) struct RunIssueScope(Option<crate::deployment::Id>);

impl RunIssueScope {
    pub(crate) fn operand<'a>(
        &mut self,
        reference: &'a IssueReference,
    ) -> Result<(String, Option<&'a str>)> {
        self.operand_with_selector(reference, None)
    }

    pub(crate) fn operand_with_selector<'a>(
        &mut self,
        reference: &'a IssueReference,
        selector: Option<&'a str>,
    ) -> Result<(String, Option<&'a str>)> {
        let (id, project) = reference.relation_path_operand();
        let embedded = project
            .map(|project| self.assert_project(project))
            .transpose()?;
        let selected = selector
            .map(|project| self.assert_project(project))
            .transpose()?;
        ensure!(
            !matches!((embedded, selected), (Some(left), Some(right)) if left != right),
            "--project does not match the issue reference"
        );
        Ok((id, embedded.or(selected)))
    }

    fn assert_project<'a>(&mut self, project: &'a str) -> Result<&'a str> {
        if project == crate::store::AUTO_PROJECT_ID {
            return Ok(project);
        }
        let (instance, local) = project_scope(project)?;
        if let Some(instance) = instance {
            ensure!(
                self.0.as_ref().is_none_or(|seen| seen == &instance),
                "run issue references cannot cross instances"
            );
            self.0 = Some(instance);
        }
        Ok(local)
    }

    pub(crate) fn wire(&mut self, reference: &IssueReference) -> Result<String> {
        let (id, project) = self.operand(reference)?;
        Ok(match project {
            Some(project) => format!("{project}/{id}"),
            None => id,
        })
    }

    pub(crate) fn apply(
        &self,
        request: reqwest::blocking::RequestBuilder,
    ) -> reqwest::blocking::RequestBuilder {
        match &self.0 {
            Some(instance) => {
                request.header(crate::deployment::EXPECT_RUN_INSTANCE, instance.to_string())
            }
            None => request,
        }
    }
}

/// Build the selected owner's project and issue paths without network lookups.
pub(crate) struct ConfiguredProject<'a> {
    pub api: &'a client::Api,
    pub owner_key: &'a str,
}

pub(crate) fn explicit_project_id(id: &str) -> Result<&str> {
    shunt::context::validate_id(id, "invalid project ID").map_err(anyhow::Error::msg)?;
    ensure!(
        id != crate::store::AUTO_PROJECT_ID,
        "project ID auto is reserved for authenticated runs"
    );
    Ok(id)
}

/// Validate a project reference and split the optional deployment prefix.
pub(crate) fn project_scope(reference: &str) -> Result<(Option<crate::deployment::Id>, &str)> {
    match reference.split_once('/') {
        Some((instance, project)) => Ok((Some(instance.parse()?), explicit_project_id(project)?)),
        None => Ok((None, explicit_project_id(reference)?)),
    }
}

fn environment_project() -> Result<Option<String>> {
    match std::env::var("SHUNT_PROJECT") {
        Ok(id) => Ok(Some(id)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => bail!("SHUNT_PROJECT must be UTF-8"),
    }
}

/// Resolve a human project reference without consulting the server.
pub(crate) fn qualified_project(reference: &str) -> Result<(crate::deployment::Id, &str)> {
    let (instance, project) = project_scope(reference)?;
    Ok((
        instance.context("expected a project reference as instance/project")?,
        project,
    ))
}

pub(crate) fn selected_project(selector: Option<&str>) -> Result<String> {
    let reference = match selector {
        Some(reference) => reference.to_owned(),
        None => environment_project()?.context("select a project as instance/project")?,
    };
    qualified_project(&reference)?;
    Ok(reference)
}

pub(crate) fn project_path(reference: &str, path: impl FnOnce(&str) -> String) -> Result<String> {
    let (instance, project) = qualified_project(reference)?;
    crate::client::qualify_instance(&instance, path(project))
}

pub(crate) fn selected_issue_project(
    reference: &IssueReference,
    selector: Option<&str>,
) -> Result<(String, String)> {
    let (operand, embedded) = reference.relation_path_operand();
    ensure!(
        !matches!((selector, embedded), (Some(explicit), Some(project)) if explicit != project),
        "--project does not match the issue reference"
    );
    Ok((operand, selected_project(embedded.or(selector))?))
}

impl ConfiguredProject<'_> {
    pub(crate) fn owner_collection_path(&self, selector: Option<&str>) -> Result<String> {
        let reference = selected_project(selector)?;
        project_path(&reference, |project| {
            format!("/v1/projects/{project}/issues")
        })
    }

    pub(crate) fn resolve_owner_project(&self, selector: Option<&str>) -> Result<String> {
        selected_project(selector)
    }

    pub(crate) fn owner_scoped_issue_path(
        &self,
        reference: &IssueReference,
        selector: Option<&str>,
    ) -> Result<String> {
        let (operand, project) = selected_issue_project(reference, selector)?;
        let collection = self.owner_collection_path(Some(&project))?;
        Ok(format!("{collection}/{operand}"))
    }

    pub(crate) fn owner_show_path(
        &self,
        reference: &IssueReference,
        selector: Option<&str>,
    ) -> Result<String> {
        self.owner_scoped_issue_path(reference, selector)
    }

    // A relation's body carries project-local references. The request path
    // supplies the instance, which must be the same for all explicit operands.
    pub(crate) fn wire_in_project(&self, issue: &IssueReference, selected: &str) -> Result<String> {
        let (_, embedded) = issue.relation_path_operand();
        let Some(embedded) = embedded else {
            return Ok(issue.wire_reference());
        };
        let (given, project) = qualified_project(embedded)?;
        let (instance, _) = qualified_project(selected)?;
        ensure!(instance == given, "issue relations cannot cross instances");
        let (number, _) = issue.relation_path_operand();
        Ok(format!("{project}/{number}"))
    }

    /// Pair a numeric relation operand with an explicit project without a lookup.
    pub(crate) fn owner_relation_operand(
        &self,
        reference: &IssueReference,
        selector: Option<&str>,
    ) -> Result<(String, Option<String>)> {
        match reference {
            IssueReference::Id(id) => Ok((id.to_string(), None)),
            IssueReference::Number { project, number } => Ok((
                number.to_string(),
                Some(self.resolve_owner_project(project.as_deref().or(selector))?),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_qualified_unqualified_and_uuid_references_and_rejects_invalid() {
        let id = Uuid::new_v4();
        assert!(matches!(
            id.to_string().parse::<IssueReference>().unwrap(),
            IssueReference::Id(parsed) if parsed == id
        ));
        // 32-digit numeric string is parsed as UUID, not issue number.
        let numeric_uuid = "00000000000040008000000000000042";
        assert!(matches!(
            numeric_uuid.parse::<IssueReference>().unwrap(),
            IssueReference::Id(_)
        ));
        assert!(matches!(
            "42".parse::<IssueReference>().unwrap(),
            IssueReference::Number {
                project: None,
                number: 42
            }
        ));
        assert!(matches!(
            "ops/7".parse::<IssueReference>().unwrap(),
            IssueReference::Number { project: Some(ref p), number: 7 } if p == "ops"
        ));
        assert!(matches!(
            "work/ops/7".parse::<IssueReference>().unwrap(),
            IssueReference::Number { project: Some(ref p), number: 7 } if p == "work/ops"
        ));

        for invalid in [
            "",
            "0",
            "-1",
            "99999999999999999999999999999",
            "a/b/c/1",
            "../ops/1",
            "ops/0",
            "ops/abc",
        ] {
            assert!(
                invalid.parse::<IssueReference>().is_err(),
                "accepted invalid reference {invalid:?}"
            );
        }
    }

    #[test]
    fn run_issue_scope_rejects_cross_instance_and_mismatched_selectors() {
        let mut scope = RunIssueScope::default();
        let first: IssueReference = "work/ops/1".parse().unwrap();
        let (num, proj) = scope
            .operand_with_selector(&first, Some("work/ops"))
            .unwrap();
        assert_eq!((num.as_str(), proj), ("1", Some("ops")));

        let mismatch: IssueReference = "work/other/2".parse().unwrap();
        assert!(
            scope
                .operand_with_selector(&mismatch, Some("work/ops"))
                .is_err()
        );

        let foreign: IssueReference = "lab/ops/3".parse().unwrap();
        assert!(scope.operand(&foreign).is_err());
    }
}
