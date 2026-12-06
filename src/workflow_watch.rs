use std::io::{self, BufRead, BufReader, Read, Write};

use anyhow::{Context, Result, anyhow, ensure};
use clap::Args;
use reqwest::StatusCode;
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use serde::Serialize;
use serde_json::Value;
use shunt::activity::ACTOR_SNAPSHOT_LIMIT_CONFLICT;
use uuid::Uuid;

use crate::client::Api;

// The server sends one JSON object per SSE frame. Bound the read even if a
// misconfigured loopback service never terminates a line.
const MAX_LINE: u64 = 64 * 1024;

#[derive(Args, Serialize)]
pub(crate) struct Watch {
    /// Issue UUID to follow.
    #[serde(skip)]
    #[arg(required_unless_present = "queue", conflicts_with = "queue")]
    issue: Option<Uuid>,
    /// Follow the external actor’s assigned states in the configured project.
    #[arg(long)]
    #[serde(skip)]
    queue: bool,
    /// Print the current snapshot at the opening high water.
    #[arg(long)]
    snapshot: bool,
    /// Include membership changes for this exact workflow state.
    #[arg(long)]
    state: Option<String>,
    /// Select this activity kind.
    #[arg(long)]
    kind: Option<String>,
    /// Replay after this saved sequence before following new changes.
    #[arg(long, allow_negative_numbers = true)]
    after: Option<i64>,
    /// Start historical filtering at this inclusive Unix timestamp in seconds.
    #[arg(long, allow_negative_numbers = true)]
    since: Option<i64>,
    /// End historical filtering at this exclusive Unix timestamp in seconds.
    #[arg(long, allow_negative_numbers = true)]
    until: Option<i64>,
    /// Preserve the original opening high water of a time-filtered replay.
    #[arg(long, allow_negative_numbers = true)]
    history_through: Option<i64>,
}

impl Watch {
    pub(crate) fn run(&self, api: &Api, key: &str) -> Result<()> {
        ensure!(
            !self.queue || crate::api_key::Kind::of(key) == Some(crate::api_key::Kind::Integration),
            "watch an individual issue with this key"
        );
        let path = self.issue.map_or_else(
            || "/v1/activity".to_owned(),
            |issue| format!("/v1/issues/{issue}/activity"),
        );
        let response = api
            .get(&path, key)
            .query(self)
            .header(ACCEPT, "text/event-stream")
            .send()
            .map_err(|_| anyhow::anyhow!("could not open activity stream"))?;
        let status = response.status();
        if !status.is_success() {
            let rejection = anyhow!("Shunt activity request rejected (HTTP {})", status.as_u16());
            if self.queue
                && self.snapshot
                && status == StatusCode::CONFLICT
                && is_actor_snapshot_limit(response)
            {
                return Err(rejection.context(
                    "The actor queue exceeds the snapshot limit. Drop `--snapshot`. If the full history is retained, run `shunt workflow watch --queue --after 0` against the same server with the same actor key.",
                ));
            }
            return Err(rejection);
        }
        ensure!(
            response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.split(';').next() == Some("text/event-stream")),
            "expected a Shunt activity stream"
        );
        copy_frames(BufReader::new(response), io::stdout().lock())
    }
}

fn is_actor_snapshot_limit(body: impl Read) -> bool {
    let expected = ACTOR_SNAPSHOT_LIMIT_CONFLICT.as_bytes();
    let mut bytes = Vec::new();
    // Read one extra byte to reject responses that only share the known prefix.
    body.take((expected.len() + 1) as u64)
        .read_to_end(&mut bytes)
        .is_ok()
        && bytes == expected
}

fn copy_frames(mut input: impl BufRead, mut output: impl Write) -> Result<()> {
    let mut line = String::new();
    let mut pending = None;
    loop {
        line.clear();
        let count = input
            .by_ref()
            .take(MAX_LINE + 1)
            .read_line(&mut line)
            .context("activity stream interrupted")?;
        if count == 0 {
            ensure!(pending.is_none(), "incomplete activity frame");
            return Ok(());
        }
        ensure!(
            count as u64 <= MAX_LINE && line.ends_with('\n'),
            "activity line incomplete or exceeds 64 KiB"
        );
        let line = line.trim_end_matches(['\r', '\n']);
        if let Some(data) = line.strip_prefix("data:") {
            ensure!(pending.is_none(), "unexpected multiline activity frame");
            let message: Value = serde_json::from_str(data)
                .map_err(|_| anyhow::anyhow!("invalid activity frame JSON"))?;
            ensure!(message.is_object(), "expected an activity object");
            pending = Some(message);
        } else if line.is_empty()
            && let Some(message) = pending.take()
        {
            serde_json::to_writer(&mut output, &message)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_limit_matches_only_the_exact_bounded_conflict() {
        let reason = ACTOR_SNAPSHOT_LIMIT_CONFLICT.as_bytes();
        assert!(is_actor_snapshot_limit(reason));
        assert!(!is_actor_snapshot_limit(&b"unrecognized conflict"[..]));
        assert!(!is_actor_snapshot_limit(
            reason.chain(std::io::repeat(b'x'))
        ));
    }

    #[test]
    fn incomplete_or_oversized_frame_does_not_emit_a_checkpoint() {
        for input in [
            b"data: {\"type\":\"checkpoint\",\"through\":42}\n".to_vec(),
            vec![b'a'; MAX_LINE as usize + 1],
        ] {
            let mut output = Vec::new();
            assert!(copy_frames(input.as_slice(), &mut output).is_err());
            assert!(output.is_empty());
        }
    }
}
