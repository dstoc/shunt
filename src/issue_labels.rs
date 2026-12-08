use serde::{Deserialize, Serialize};

use crate::issue_reference::{ConfiguredProject, IssueReference};

pub(crate) const MAX_LABELS: usize = 32;
const MAX_LABEL_BYTES: usize = 64;

pub(crate) fn valid_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= MAX_LABEL_BYTES
        && label.trim() == label
        && !label.chars().any(char::is_control)
}

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// List an issue's labels.
    List {
        /// Issue UUID, instance/project/number, or number in scope.
        issue: IssueReference,
    },
    /// Add a label.
    Add(Edit),
    /// Remove a label.
    Remove(Edit),
}

#[derive(clap::Args)]
pub(crate) struct Edit {
    /// Issue UUID, instance/project/number, or number in scope.
    issue: IssueReference,
    /// Exact label name.
    label: String,
    /// Observed issue version.
    #[arg(long)]
    base_version: i64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Change {
    pub(crate) base_version: i64,
    pub(crate) label: String,
    pub(crate) operation: Operation,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Operation {
    Add,
    Remove,
}

#[derive(Debug, Serialize, ts_rs::TS)]
pub(crate) struct Labels {
    pub(crate) version: i64,
    pub(crate) labels: Vec<String>,
}

#[derive(Serialize, ts_rs::TS)]
pub(crate) struct LabelChangeReceipt {
    pub(crate) version: i64,
    pub(crate) changed: bool,
}

impl Command {
    pub(crate) fn run(
        self,
        project: &ConfiguredProject<'_>,
        selector: Option<&str>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            matches!(
                crate::api_key::Kind::of(project.owner_key),
                Some(crate::api_key::Kind::Owner | crate::api_key::Kind::Integration)
            ),
            "issue label is not available with this credential"
        );
        let (issue, change) = match self {
            Self::List { issue } => (issue, None),
            Self::Add(edit) => edit.into_request(Operation::Add),
            Self::Remove(edit) => edit.into_request(Operation::Remove),
        };
        let issue = project.owner_scoped_issue_path(&issue, selector)?;
        let path = format!("{issue}/labels");
        let request = match change {
            Some(edit) => project
                .api
                .request(reqwest::Method::PATCH, &path, project.owner_key)
                .json(&edit),
            None => project.api.get(&path, project.owner_key),
        };
        crate::print_json(&crate::client::request_bounded(request, 8192)?)
    }
}

impl Edit {
    fn into_request(self, operation: Operation) -> (IssueReference, Option<Change>) {
        (
            self.issue,
            Some(Change {
                base_version: self.base_version,
                label: self.label,
                operation,
            }),
        )
    }
}
