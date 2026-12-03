use uuid::Uuid;

use crate::issue_reference::IssueReference;

#[derive(clap::Args)]
pub(crate) struct PendingAttempt {
    /// Issue number in the configured project or issue UUID.
    pub id: IssueReference,
    /// Exact attempt ID returned by issue show.
    #[arg(long)]
    pub run: Uuid,
    /// Issue version returned by issue show.
    #[arg(long)]
    pub base_version: i64,
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AttemptVersion {
    pub base_version: i64,
}

#[derive(Clone, Copy)]
pub(crate) enum PendingAction {
    Cancel,
    Resume,
}

impl PendingAction {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Cancel => "cancel",
            Self::Resume => "resume",
        }
    }
}
