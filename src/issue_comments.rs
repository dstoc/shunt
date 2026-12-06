use std::io::{self, IsTerminal, Read};

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const MAX_COMMENT_BYTES: usize = 4096;

#[derive(Clone, Copy)]
pub(crate) enum CommentTarget<'a> {
    Unscoped(Uuid),
    Scoped {
        project: &'a str,
        reference: &'a str,
    },
}

impl From<Uuid> for CommentTarget<'_> {
    fn from(id: Uuid) -> Self {
        Self::Unscoped(id)
    }
}

#[derive(clap::Args, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AppendComment {
    /// Comment text, or "-" to read from stdin.
    ///
    /// Maximum 4,096 UTF-8 bytes. Use --body=-text for a leading dash.
    #[arg(long)]
    pub body: String,
    /// Issue version returned by issue show.
    #[arg(long, required_unless_present = "blind", conflicts_with = "blind")]
    pub base_version: Option<i64>,
    /// Append against the current issue version.
    #[arg(long)]
    #[serde(default)]
    pub blind: bool,
    /// Reuse this ID to retry the same comment.
    #[arg(long, default_value_t = Uuid::new_v4())]
    pub request_id: Uuid,
}

impl AppendComment {
    pub(crate) fn resolve_cli_body(mut self) -> anyhow::Result<Self> {
        self.body = resolve_cli_body(self.body)?;
        Ok(self)
    }

    pub(crate) fn validate_body(&self) -> Result<(), &'static str> {
        validate_body(&self.body)
    }
}

#[derive(clap::Args, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EditComment {
    /// Replacement text, or "-" to read from stdin.
    #[arg(long)]
    pub body: String,
    /// Current comment revision.
    #[arg(long)]
    pub base_revision: i64,
    /// Reuse this ID to retry the same edit.
    #[arg(long, default_value_t = Uuid::new_v4())]
    pub request_id: Uuid,
}

impl EditComment {
    pub(crate) fn resolve_cli_body(mut self) -> anyhow::Result<Self> {
        self.body = resolve_cli_body(self.body)?;
        Ok(self)
    }
}

fn resolve_cli_body(body: String) -> anyhow::Result<String> {
    if body != "-" {
        return Ok(body);
    }

    let stdin = io::stdin();
    ensure!(
        !stdin.is_terminal(),
        "--body - requires a pipe or input redirection"
    );
    let mut bytes = Vec::new();
    stdin
        .lock()
        .take((MAX_COMMENT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .context("could not read comment from stdin")?;
    ensure!(
        bytes.len() <= MAX_COMMENT_BYTES,
        "stdin comment exceeds {MAX_COMMENT_BYTES} bytes"
    );
    let body = String::from_utf8(bytes).context("comment stdin must be valid UTF-8")?;
    validate_body(&body).map_err(anyhow::Error::msg)?;
    Ok(body)
}

pub(crate) fn validate_body(body: &str) -> Result<(), &'static str> {
    if body.len() > MAX_COMMENT_BYTES || body.contains('\0') || body.trim().is_empty() {
        return Err("expected nonblank comment text of at most 4096 bytes without NUL");
    }
    Ok(())
}

#[derive(clap::Args, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListComments {
    /// Resume after this issue version.
    #[arg(long)]
    pub after: Option<i64>,
}

#[derive(Serialize, ts_rs::TS)]
pub(crate) struct CommentReceipt {
    pub issue_version: i64,
    pub sequence: i64,
}

#[derive(Serialize, ts_rs::TS)]
pub(crate) struct Comment {
    #[serde(flatten)]
    pub receipt: CommentReceipt,
    pub revision: i64,
    pub timestamp: i64,
    pub body: String,
}

#[derive(Serialize, ts_rs::TS)]
pub(crate) struct CommentPage {
    pub items: Vec<Comment>,
    pub next_after: Option<i64>,
}

#[derive(Serialize, ts_rs::TS)]
pub(crate) struct CommentEditReceipt {
    pub revision: i64,
    pub issue_version: i64,
    pub sequence: i64,
}

#[derive(clap::Args, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListCommentHistory {
    /// Resume after this comment revision.
    #[arg(long)]
    pub after: Option<i64>,
}

#[derive(Serialize, ts_rs::TS)]
pub(crate) struct CommentRevision {
    pub revision: i64,
    pub timestamp: i64,
    pub body: String,
}

#[derive(Serialize, ts_rs::TS)]
pub(crate) struct CommentHistory {
    pub items: Vec<CommentRevision>,
    pub next_after: Option<i64>,
}
