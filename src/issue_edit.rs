pub(crate) use shunt_api::issues::EditIssue;

#[derive(clap::Args)]
pub(crate) struct EditArgs {
    /// New issue title.
    #[arg(long)]
    pub task: String,
    /// Issue version returned by issue show.
    #[arg(long)]
    pub base_version: i64,
}

impl From<EditArgs> for EditIssue {
    fn from(args: EditArgs) -> Self {
        Self {
            task: args.task,
            base_version: args.base_version,
        }
    }
}
