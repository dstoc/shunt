use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::client;
use crate::issue_reference::{ConfiguredProject, IssueReference};
use crate::project_pause::ProjectRecord;

const TITLE_SUMMARY_CHARS: usize = 80;

#[derive(clap::Args)]
pub(crate) struct Options {
    #[command(flatten)]
    query: IssueList,
    /// Print the page as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IssueList {
    /// List only your active claims (run key).
    #[arg(long)]
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub claimed: bool,
    /// Find an exact issue number in the selected project.
    #[arg(long)]
    pub number: Option<i64>,
    /// Find literal text in the issue title. ASCII letters match without regard to case.
    #[arg(long)]
    pub search: Option<String>,
    /// Filter by exact workflow state ID.
    #[arg(long)]
    pub state: Option<String>,
    /// Filter by the issue workflow's current revision.
    #[arg(long)]
    pub workflow_revision: Option<u32>,
    /// Maximum issues returned, from 1 to 32 (default 32).
    #[arg(long)]
    pub limit: Option<usize>,
    /// Continue with the cursor from an earlier page using the same filters.
    #[arg(long)]
    pub cursor: Option<String>,
}

#[derive(Deserialize, Serialize, ts_rs::TS)]
pub(crate) struct IssuePage {
    pub items: Vec<IssueSummary>,
    pub next_cursor: Option<String>,
}

#[derive(Deserialize, Serialize, ts_rs::TS)]
pub(crate) struct IssueSummary {
    pub issue_id: String,
    pub number: i64,
    pub title: String,
    pub version: i64,
    pub workflow_revision: u32,
    pub workflow_state: Option<String>,
}

impl Options {
    pub(crate) fn run(self, project: &ConfiguredProject<'_>, selector: Option<&str>) -> Result<()> {
        anyhow::ensure!(!self.query.claimed, "--claimed requires a run key");
        let (path, selected) = project.owner_collection(selector)?;
        let bytes = client::request(project.api.get(&path, project.owner_key).query(&self.query))?;
        self.display(&bytes, Some(display_project(&selected)))
    }

    pub(crate) fn run_for_agent(self, request: reqwest::blocking::RequestBuilder) -> Result<()> {
        let bytes = client::request(request.query(&self.query))?;
        self.display(&bytes, None)
    }

    fn display(&self, bytes: &[u8], project: Option<&str>) -> Result<()> {
        if self.json {
            return crate::print_json(bytes);
        }

        let IssuePage { items, next_cursor } = serde_json::from_slice(bytes)?;
        if items.is_empty() {
            println!("No issues on this page.");
        } else {
            let heading = if project.is_some() {
                "REFERENCE"
            } else {
                "ISSUE UUID"
            };
            let references: Vec<_> = items
                .iter()
                .map(|item| match project {
                    Some(project) => IssueReference::format_number(project, item.number),
                    None => item.issue_id.clone(),
                })
                .collect();
            let reference_width = references
                .iter()
                .map(|reference| reference.chars().count())
                .max()
                .unwrap_or_default()
                .max(heading.len());
            let state_width = items
                .iter()
                .filter_map(|item| item.workflow_state.as_deref())
                .map(|state| state.escape_debug().count())
                .max()
                .unwrap_or_default()
                .max("STATE".len());
            println!(
                "{heading:>reference_width$}  {:<state_width$}  TITLE",
                "STATE"
            );
            for (item, reference) in items.into_iter().zip(references) {
                let state = item
                    .workflow_state
                    .as_deref()
                    .unwrap_or("-")
                    .escape_debug()
                    .to_string();
                println!(
                    "{reference:>reference_width$}  {state:<state_width$}  {}",
                    title_summary(&item.title)
                );
            }
        }
        if let Some(next) = next_cursor {
            println!("Next --cursor value: {next:?}");
        }
        Ok(())
    }
}

fn display_project(project: &ProjectRecord) -> &str {
    let name = &project.name;
    // Escaping an unprintable name would produce a different selector. Use
    // the stable ID when the terminal cannot show the name as entered.
    let literal = !name.is_empty()
        && name.trim_start() == name
        && name
            .chars()
            .all(|ch| matches!(ch, '\'' | '"' | '\\') || ch.escape_debug().count() == 1);
    if literal { name } else { &project.id }
}

fn title_summary(title: &str) -> String {
    let line = title.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((end, _)) = line.char_indices().nth(TITLE_SUMMARY_CHARS) {
        format!("{:?}…", &line[..end])
    } else {
        format!("{line:?}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_labels_use_an_exact_name_or_a_terminal_safe_id() {
        for (name, expected) in [
            ("Ops / Night Shift", "Ops / Night Shift"),
            ("Ops\nNight", "ops"),
            ("Ops\u{202e}", "ops"),
            (" Ops", "ops"),
        ] {
            let project = ProjectRecord {
                id: "ops".into(),
                name: name.into(),
                default_workflow_id: uuid::Uuid::nil(),
            };
            assert_eq!(display_project(&project), expected);
        }
    }
}
