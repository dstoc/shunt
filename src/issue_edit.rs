pub(crate) use shunt_api::issues::EditIssue;

#[derive(clap::Args)]
pub(crate) struct EditArgs {
    /// New issue title.
    #[arg(long, required_unless_present = "description")]
    pub title: Option<String>,
    /// Markdown description. Use "-" for stdin or "" to clear it.
    #[arg(long, required_unless_present = "title")]
    pub description: Option<String>,
    /// Apply only if the issue is still at this version. Omit to use the current version.
    #[arg(long)]
    pub base_version: Option<i64>,
}

impl EditArgs {
    pub(crate) fn resolve(self) -> anyhow::Result<EditIssue> {
        Ok(EditIssue {
            task: self.title,
            description: crate::issue_create::description(self.description)?,
            base_version: self.base_version,
        })
    }
}
