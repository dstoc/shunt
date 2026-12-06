#[derive(clap::Args, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EditIssue {
    /// New issue title.
    #[arg(long)]
    pub task: String,
    /// Issue version returned by issue show.
    #[arg(long)]
    pub base_version: i64,
}
