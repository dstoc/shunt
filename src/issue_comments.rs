use std::io::{self, IsTerminal, Read};

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const MAX_COMMENT_BYTES: usize = 4096;

#[derive(clap::Args, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AppendComment {
    /// Comment text, or '-' to read up to 4096 UTF-8 bytes from stdin.
    /// Use --body=-text for text beginning with a dash.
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

impl AppendComment {
    pub(crate) fn resolve_cli_body(mut self) -> anyhow::Result<Self> {
        if self.body != "-" {
            return Ok(self);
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
        self.body = String::from_utf8(bytes).context("comment stdin must be valid UTF-8")?;
        self.validate_body().map_err(anyhow::Error::msg)?;
        Ok(self)
    }

    pub(crate) fn validate_body(&self) -> Result<(), &'static str> {
        if self.body.len() > MAX_COMMENT_BYTES
            || self.body.contains('\0')
            || self.body.trim().is_empty()
        {
            return Err("expected nonblank comment text of at most 4096 bytes without NUL");
        }
        Ok(())
    }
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
    pub timestamp: i64,
    pub body: String,
}

#[derive(Serialize, ts_rs::TS)]
pub(crate) struct CommentPage {
    pub items: Vec<Comment>,
    pub next_after: Option<i64>,
}
