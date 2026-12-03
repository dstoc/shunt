use std::str::FromStr;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use uuid::Uuid;

use crate::client;

#[derive(Clone, Copy)]
pub(crate) enum IssueReference {
    Id(Uuid),
    Number(i64),
}

impl FromStr for IssueReference {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        // UUID parsing also accepts 32 digits without hyphens.
        if let Ok(id) = Uuid::parse_str(value) {
            return Ok(Self::Id(id));
        }
        if value.bytes().all(|b| b.is_ascii_digit())
            && let Ok(number) = value.parse::<i64>()
            && number > 0
        {
            return Ok(Self::Number(number));
        }
        Err("expected a positive issue number in the configured project or an issue UUID")
    }
}

impl IssueReference {
    pub(crate) fn run_scoped_id(self) -> Result<Uuid> {
        match self {
            Self::Id(id) => Ok(id),
            Self::Number(_) => bail!("run-scoped blocker edits require issue UUIDs"),
        }
    }
}

/// Resolve numbers through the selected server's existing owner project list.
/// Future project selection belongs here, before any UUID-based command.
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
    pub(crate) fn resolve(&self, reference: IssueReference) -> Result<Uuid> {
        let number = match reference {
            IssueReference::Id(id) => return Ok(id),
            IssueReference::Number(number) => number,
        };
        let bytes = client::request(
            self.api
                .get("/v1/issues", self.owner_key)
                .query(&[("number", number)]),
        )
        .with_context(|| format!("look up issue number {number} in the configured project"))?;
        let page: LookupPage =
            serde_json::from_slice(&bytes).context("invalid issue lookup response")?;
        match (page.items.as_slice(), page.next_cursor) {
            ([], None) => bail!("issue number {number} was not found in the configured project"),
            ([issue], None) if issue.number == number => Ok(issue.issue_id),
            _ => bail!(
                "expected one exact result for issue number {number} in the configured project"
            ),
        }
    }

    pub(crate) fn resolve_relation(
        &self,
        argument: &str,
        reference: IssueReference,
    ) -> Result<Uuid> {
        let id = self
            .resolve(reference)
            .with_context(|| format!("resolve {argument}"))?;
        if let IssueReference::Number(number) = reference {
            eprintln!("Resolved {argument} issue number {number} to {id}");
        }
        Ok(id)
    }
}
