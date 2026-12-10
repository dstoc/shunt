use anyhow::Result;
pub(crate) use shunt_api::issues::{IssueList, IssuePage, IssueSummary};

use crate::client;
use crate::issue_reference::{ConfiguredProject, IssueReference};

const TITLE_SUMMARY_CHARS: usize = 80;

#[derive(clap::Args)]
pub(crate) struct Options {
    #[command(flatten)]
    query: ListArgs,
}

#[derive(clap::Args)]
struct ListArgs {
    /// List only your active claims.
    #[arg(long)]
    pub claimed: bool,
    /// List undecided proposals and their review versions (direct members only).
    #[arg(long, conflicts_with = "claimed")]
    pub pending_proposals: bool,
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

impl From<ListArgs> for IssueList {
    fn from(a: ListArgs) -> Self {
        Self {
            claimed: a.claimed,
            pending_proposals: a.pending_proposals,
            number: a.number,
            search: a.search,
            state: a.state,
            workflow_revision: a.workflow_revision,
            limit: a.limit,
            cursor: a.cursor,
        }
    }
}

impl Options {
    pub(crate) fn run(
        self,
        project: &ConfiguredProject<'_>,
        selector: Option<&str>,
        table: bool,
    ) -> Result<()> {
        anyhow::ensure!(!self.query.claimed, "--claimed requires a run key");
        let pending = self.query.pending_proposals;
        anyhow::ensure!(
            !pending
                || crate::api_key::Kind::of(project.owner_key) == Some(crate::api_key::Kind::Owner),
            "--pending-proposals requires a member key"
        );
        let selected = project.resolve_owner_project(selector)?;
        let path = project.owner_collection_path(Some(&selected))?;
        let bytes = client::request(
            project
                .api
                .get(&path, project.owner_key)
                .query(&IssueList::from(self.query)),
        )?;
        Self::display(table, &bytes, Some(&selected), pending)
    }

    pub(crate) fn run_for_agent(
        self,
        table: bool,
        request: reqwest::blocking::RequestBuilder,
    ) -> Result<()> {
        anyhow::ensure!(
            !self.query.pending_proposals,
            "--pending-proposals requires a member key"
        );
        let bytes = client::request(request.query(&IssueList::from(self.query)))?;
        Self::display(table, &bytes, None, false)
    }

    fn display(table: bool, bytes: &[u8], project: Option<&str>, pending: bool) -> Result<()> {
        if !table {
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
            let version_heading = if pending { "  VERSION" } else { "" };
            println!(
                "{heading:>reference_width$}  {:<state_width$}{version_heading}  TITLE",
                "STATE"
            );
            for (item, reference) in items.into_iter().zip(references) {
                let state = item
                    .workflow_state
                    .as_deref()
                    .unwrap_or("-")
                    .escape_debug()
                    .to_string();
                let version = if pending {
                    format!("  {:>7}", item.version)
                } else {
                    String::new()
                };
                println!(
                    "{reference:>reference_width$}  {state:<state_width$}{version}  {}",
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

fn title_summary(title: &str) -> String {
    let line = title.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((end, _)) = line.char_indices().nth(TITLE_SUMMARY_CHARS) {
        format!("{:?}…", &line[..end])
    } else {
        format!("{line:?}")
    }
}
