use serde::{Deserialize, Serialize};

#[derive(clap::Args)]
pub(crate) struct Cli {
    /// Issue UUID or project-local number.
    pub(crate) id: crate::issue_reference::IssueReference,
    /// Let your runners claim this issue.
    #[arg(long, conflicts_with = "deny", requires = "base_version")]
    pub(crate) allow: bool,
    /// Stop your runners from claiming this issue.
    #[arg(long, conflicts_with = "allow", requires = "base_version")]
    pub(crate) deny: bool,
    /// Observed issue version.
    #[arg(long, value_name = "VERSION")]
    pub(crate) base_version: Option<i64>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetConsent {
    pub(crate) base_version: i64,
    pub(crate) allowed: bool,
}

#[derive(Serialize, ts_rs::TS)]
pub(crate) struct Consent {
    pub(crate) version: i64,
    pub(crate) allowed: bool,
}
