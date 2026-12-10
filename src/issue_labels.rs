use serde::Serialize;

use crate::issue_reference::{ConfiguredProject, IssueReference};

pub(crate) const MAX_LABELS: usize = 32;
pub(crate) use shunt_api::issues::{
    LabelChange as Change, LabelChangeReceipt, LabelOperation as Operation, valid_label,
};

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
    /// Apply only if the issue is still at this version. Omit to use the current version.
    #[arg(long)]
    base_version: Option<i64>,
}

#[derive(Debug, Serialize, ts_rs::TS)]
pub(crate) struct Labels {
    pub(crate) version: i64,
    pub(crate) labels: Vec<String>,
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
