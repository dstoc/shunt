use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::client::{self, Api};

const TASK_SUMMARY_CHARS: usize = 80;

#[derive(clap::Args)]
pub(crate) struct Options {
    /// List issues in this project. Defaults to the sole configured project.
    #[arg(long)]
    project: Option<String>,
    #[command(flatten)]
    query: IssueList,
    /// Print the page as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IssueList {
    /// Find an exact issue number in the selected project.
    #[arg(long)]
    pub number: Option<i64>,
    /// Find literal text in the task. ASCII letters match without regard to case.
    #[arg(long)]
    pub search: Option<String>,
    /// Filter by exact workflow state ID.
    #[arg(long)]
    pub state: Option<String>,
    /// Filter by the issue's pinned workflow revision.
    #[arg(long)]
    pub workflow_revision: Option<u32>,
    /// Maximum issues returned, from 1 to 32 (default 32).
    #[arg(long)]
    pub limit: Option<usize>,
    /// Continue with the cursor from an earlier page using the same filters.
    #[arg(long)]
    pub cursor: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct IssuePage {
    pub items: Vec<IssueSummary>,
    pub next_cursor: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct IssueSummary {
    pub issue_id: String,
    pub number: i64,
    pub task: String,
    pub version: i64,
    pub workflow_revision: u32,
    pub workflow_state: Option<String>,
}

impl Options {
    pub(crate) fn run(self, api: &Api, key: &str) -> Result<()> {
        let project = match self.project {
            Some(project) => project,
            None => {
                let bytes =
                    client::request_bounded(api.get(crate::project_pause::PATH, key), 4096)?;
                serde_json::from_slice::<crate::project_pause::ProjectView>(&bytes)?.project_id
            }
        };
        shunt::context::validate_id(&project, "invalid project ID").map_err(anyhow::Error::msg)?;
        let bytes = client::request(
            api.get(&format!("/v1/projects/{project}/issues"), key)
                .query(&self.query),
        )?;
        if self.json {
            return crate::print_json(&bytes);
        }

        let IssuePage { items, next_cursor } = serde_json::from_slice(&bytes)?;
        if items.is_empty() {
            println!("No issues on this page.");
        } else {
            let number_width = items
                .iter()
                .map(|item| item.number.to_string().len())
                .max()
                .unwrap_or_default()
                .max("NUMBER".len());
            let state_width = items
                .iter()
                .filter_map(|item| item.workflow_state.as_deref())
                .map(|state| state.escape_debug().count())
                .max()
                .unwrap_or_default()
                .max("STATE".len());
            println!(
                "{:>number_width$}  {:<state_width$}  TASK",
                "NUMBER", "STATE"
            );
            for item in items {
                let state = item
                    .workflow_state
                    .as_deref()
                    .unwrap_or("-")
                    .escape_debug()
                    .to_string();
                println!(
                    "{:>number_width$}  {state:<state_width$}  {}",
                    item.number,
                    task_summary(&item.task)
                );
            }
        }
        if let Some(next) = next_cursor {
            println!("Next --cursor value: {next:?}");
        }
        Ok(())
    }
}

fn task_summary(task: &str) -> String {
    let line = task.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((end, _)) = line.char_indices().nth(TASK_SUMMARY_CHARS) {
        format!("{:?}…", &line[..end])
    } else {
        format!("{line:?}")
    }
}
