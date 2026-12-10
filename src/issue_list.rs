use anyhow::Result;
use shunt_api::issues::IssueStatus;
pub(crate) use shunt_api::issues::{IssueList, IssuePage, IssueSummary};
use std::io::{self, Write};

use crate::client;
use crate::issue_reference::{ConfiguredProject, IssueReference};

const TITLE_SUMMARY_CHARS: usize = 80;

#[derive(clap::Args)]
pub(crate) struct Options {
    #[command(flatten)]
    query: ListArgs,
    /// Include workflow and state IDs in table output. Requires --output table.
    #[arg(long)]
    verbose: bool,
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
    /// Include duplicates in ordinary lists.
    #[arg(long)]
    pub include_duplicates: bool,
    /// Include issues in a stored terminal state in ordinary lists.
    #[arg(long)]
    pub include_terminal: bool,
    /// Filter by workflow UUID or exact name.
    #[arg(long)]
    pub workflow: Option<String>,
    /// Filter by effective issue status, not runner eligibility.
    #[arg(long, value_parser = parse_status)]
    pub effective_status: Option<shunt_api::issues::IssueStatus>,
    /// Filter by state UUID, or by exact state name with --workflow.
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

fn parse_status(s: &str) -> Result<shunt_api::issues::IssueStatus, String> {
    serde_json::from_value(serde_json::Value::String(s.to_owned())).map_err(|e| e.to_string())
}

impl From<ListArgs> for IssueList {
    fn from(a: ListArgs) -> Self {
        Self {
            claimed: a.claimed,
            workflow: a.workflow,
            effective_status: a.effective_status,
            include_duplicates: a.include_duplicates,
            include_terminal: a.include_terminal,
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
        self.validate_output(table)?;
        anyhow::ensure!(!self.query.claimed, "--claimed requires a run key");
        let pending = self.query.pending_proposals;
        anyhow::ensure!(
            !pending
                || crate::api_key::Kind::of(project.owner_key) == Some(crate::api_key::Kind::Owner),
            "--pending-proposals requires a member key"
        );
        let selected = project.resolve_owner_project(selector)?;
        let path = project.owner_collection_path(Some(&selected))?;
        let bytes = client::request_issue_selection(
            project
                .api
                .get(&path, project.owner_key)
                .query(&IssueList::from(self.query)),
        )?;
        Self::display(table, self.verbose, &bytes, Some(&selected), pending)
    }

    pub(crate) fn run_for_agent(
        self,
        table: bool,
        request: reqwest::blocking::RequestBuilder,
    ) -> Result<()> {
        self.validate_output(table)?;
        anyhow::ensure!(
            !self.query.pending_proposals,
            "--pending-proposals requires a member key"
        );
        let bytes = client::request_issue_selection(request.query(&IssueList::from(self.query)))?;
        Self::display(table, self.verbose, &bytes, None, false)
    }

    fn validate_output(&self, table: bool) -> Result<()> {
        anyhow::ensure!(!self.verbose || table, "--verbose requires --output table");
        Ok(())
    }

    fn display(
        table: bool,
        verbose: bool,
        bytes: &[u8],
        project: Option<&str>,
        pending: bool,
    ) -> Result<()> {
        if !table {
            return crate::print_json(bytes);
        }
        let page = serde_json::from_slice(bytes)?;
        write_table(io::stdout().lock(), page, project, pending, verbose)
    }
}

fn write_table(
    mut out: impl Write,
    IssuePage { items, next_cursor }: IssuePage,
    project: Option<&str>,
    pending: bool,
    verbose: bool,
) -> Result<()> {
    if items.is_empty() {
        writeln!(out, "No issues on this page.")?;
    } else {
        let mut headings = vec![
            if project.is_some() {
                "REFERENCE"
            } else {
                "ISSUE UUID"
            },
            "STATE",
            "CATEGORY",
            "STATUS",
        ];
        if verbose {
            headings.extend(["WORKFLOW", "WORKFLOW ID", "STATE ID"]);
        }
        if pending {
            headings.push("VERSION");
        }
        // Leave the final title unpadded.
        let rows: Vec<_> = items
            .into_iter()
            .map(|item| {
                let state_label = item
                    .workflow_state_name
                    .as_deref()
                    .or(item.workflow_state.as_deref());
                let mut columns = vec![
                    match project {
                        Some(project) => IssueReference::format_number(project, item.number),
                        None => item.issue_id,
                    },
                    table_value(state_label),
                    table_value(item.workflow_state_kind.as_deref()),
                    item.effective_status.map_or("-", status_name).into(),
                ];
                if verbose {
                    columns.extend([
                        table_value(item.workflow_name.as_deref()),
                        table_value(Some(&item.workflow_id)),
                        table_value(item.workflow_state.as_deref()),
                    ]);
                }
                if pending {
                    columns.push(item.version.to_string());
                }
                (columns, title_summary(&item.title))
            })
            .collect();
        let mut widths: Vec<_> = headings.iter().map(|v| v.len()).collect();
        for (columns, _) in &rows {
            for (width, column) in widths.iter_mut().zip(columns) {
                *width = (*width).max(column.chars().count());
            }
        }
        for (heading, width) in headings.iter().zip(&widths) {
            write!(out, "{heading:<width$}  ")?;
        }
        writeln!(out, "TITLE")?;
        for (columns, title) in rows {
            for (column, width) in columns.iter().zip(&widths) {
                write!(out, "{column:<width$}  ")?;
            }
            writeln!(out, "{title}")?;
        }
    }
    if let Some(next) = next_cursor {
        writeln!(out, "Next --cursor value: {next:?}")?;
    }
    Ok(())
}

fn table_value(value: Option<&str>) -> String {
    value.unwrap_or("-").escape_debug().to_string()
}

fn status_name(status: IssueStatus) -> &'static str {
    match status {
        IssueStatus::Quarantined => "quarantined",
        IssueStatus::Terminal => "terminal",
        IssueStatus::Backlog => "backlog",
        IssueStatus::Claimed => "claimed",
        IssueStatus::Blocked => "blocked",
        IssueStatus::Parked => "parked",
        IssueStatus::Ready => "ready",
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_and_verbose_tables_distinguish_state_category_and_status() -> Result<()> {
        fn page() -> IssuePage {
            IssuePage {
                items: vec![IssueSummary {
                    issue_id: "test-issue-id".into(),
                    number: 7,
                    title: "Review the output".into(),
                    version: 42,
                    workflow_id: "test-workflow-id".into(),
                    workflow_name: Some("Code review".into()),
                    workflow_state_name: Some("Review".into()),
                    workflow_state_kind: Some("active".into()),
                    effective_status: Some(IssueStatus::Blocked),
                    workflow_revision: 3,
                    workflow_state: Some("test-state-id".into()),
                }],
                next_cursor: Some("next".into()),
            }
        }

        for verbose in [false, true] {
            let mut output = vec![];
            write_table(&mut output, page(), Some("work/default"), true, verbose)?;
            let text = String::from_utf8(output)?;
            for value in [
                "REFERENCE",
                "STATE",
                "CATEGORY",
                "STATUS",
                "VERSION",
                "TITLE",
                "work/default/7",
                "Review",
                "active",
                "blocked",
                "42",
                "Review the output",
                "Next --cursor value:",
            ] {
                assert!(text.contains(value), "{value} missing from {text}");
            }
            for value in [
                "WORKFLOW",
                "STATE ID",
                "Code review",
                "test-workflow-id",
                "test-state-id",
            ] {
                assert_eq!(text.contains(value), verbose, "{value}: {text}");
            }
        }
        Ok(())
    }

    #[test]
    fn empty_table_preserves_cursor() -> Result<()> {
        let mut output = vec![];
        write_table(
            &mut output,
            IssuePage {
                items: vec![],
                next_cursor: Some("next".into()),
            },
            None,
            false,
            false,
        )?;
        assert_eq!(
            String::from_utf8(output)?,
            "No issues on this page.\nNext --cursor value: \"next\"\n"
        );
        Ok(())
    }
}
