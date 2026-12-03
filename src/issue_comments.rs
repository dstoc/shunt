use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub(crate) const MAX_COMMENT_BYTES: usize = 4096;

#[derive(clap::Args, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AppendComment {
    /// Comment text, up to 4096 UTF-8 bytes.
    #[arg(long)]
    pub body: String,
    /// Issue version returned by issue show.
    #[arg(long, required_unless_present = "blind", conflicts_with = "blind")]
    pub base_version: Option<i64>,
    /// Append against the current issue version.
    #[arg(long)]
    #[serde(default)]
    pub blind: bool,
    /// Reuse this ID when retrying the same append across invocations.
    #[arg(long, default_value_t = Uuid::new_v4())]
    pub request_id: Uuid,
}

#[derive(clap::Args, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListComments {
    /// Resume after this issue version.
    #[arg(long)]
    pub after: Option<i64>,
}

#[derive(Serialize)]
pub(crate) struct CommentReceipt {
    pub issue_version: i64,
    pub sequence: i64,
}

#[derive(Serialize)]
pub(crate) struct Comment {
    #[serde(flatten)]
    pub receipt: CommentReceipt,
    pub timestamp: i64,
    pub body: String,
}

#[derive(Serialize)]
pub(crate) struct CommentPage {
    pub items: Vec<Comment>,
    pub next_after: Option<i64>,
}
