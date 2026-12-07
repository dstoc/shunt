use std::io::{self, BufRead, BufReader, Read, Write};

use anyhow::{Context, Result, anyhow, ensure};
use clap::Args;
use reqwest::StatusCode;
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use serde::Serialize;
use serde_json::Value;
use shunt::activity::ACTOR_SNAPSHOT_LIMIT_CONFLICT;
use uuid::Uuid;

use crate::{
    client::Api,
    issue_reference::{ConfiguredProject, IssueReference, RunIssueScope},
};

// The server sends one JSON object per SSE frame. Bound the read even if a
// misconfigured loopback service never terminates a line.
const MAX_LINE: u64 = 64 * 1024;
// Two 8 KiB text fields can expand sixfold when JSON escapes control bytes.
const MAX_RUN_LINE: u64 = 128 * 1024;

#[derive(Args, Serialize)]
pub(crate) struct Watch {
    /// Issue UUID to follow.
    #[serde(skip)]
    #[arg(required_unless_present = "queue", conflicts_with = "queue")]
    issue: Option<Uuid>,
    /// Follow the external actor’s assigned states in the default project.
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
        open_watch(
            api.get(&path, key).query(self),
            self.queue && self.snapshot,
            MAX_LINE,
        )
    }
}

#[derive(Args)]
pub(crate) struct IssueWatch {
    /// Issue UUID, instance/project/number, or bare number in scope.
    issue: IssueReference,
    /// Print the current issue before following changes.
    #[arg(long)]
    snapshot: bool,
    /// Resume after a checkpoint. Use 0 for all visible history.
    #[arg(long)]
    after: Option<String>,
    #[command(flatten)]
    filters: IssueFilters,
}

#[derive(Args, Serialize, Default, PartialEq, Eq)]
struct IssueFilters {
    /// Include membership changes for this exact workflow state.
    #[arg(long)]
    state: Option<String>,
    /// Select this activity kind.
    #[arg(long)]
    kind: Option<String>,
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

#[derive(Serialize)]
struct Opening<T> {
    snapshot: bool,
    after: Option<T>,
}

impl IssueWatch {
    pub(crate) fn run_for_agent(
        &self,
        api: &Api,
        actor: (Uuid, Uuid),
        key: &str,
        selected: Option<&str>,
    ) -> Result<()> {
        ensure!(
            self.filters == IssueFilters::default(),
            "state, kind, and time filters are not supported on this issue watch"
        );
        let mut scope = RunIssueScope::default();
        let (issue, project) = scope.operand_with_selector(&self.issue, selected)?;
        let project = project.unwrap_or(crate::store::AUTO_PROJECT_ID);
        let path = format!("/v1/projects/{project}/issues/{issue}/activity");
        open_watch(
            scope.apply(
                api.get(&path, key)
                    .query(&[("run_id", actor.0), ("execution_id", actor.1)])
                    .query(&Opening {
                        snapshot: self.snapshot,
                        after: self.after.as_deref(),
                    }),
            ),
            false,
            MAX_RUN_LINE,
        )
    }

    pub(crate) fn run_for_user(&self, api: &Api, key: &str, selected: Option<&str>) -> Result<()> {
        let project = ConfiguredProject {
            api,
            owner_key: key,
        };
        let path = match (&self.issue, selected) {
            (IssueReference::Id(_), None) => project.owner_show_path(&self.issue, None)?,
            _ => project.owner_scoped_issue_path(&self.issue, selected)?,
        };
        let after = self
            .after
            .as_deref()
            .map(str::parse::<i64>)
            .transpose()
            .context("--after must be an activity sequence number")?;
        open_watch(
            api.get(&format!("{path}/activity"), key)
                .query(&Opening {
                    snapshot: self.snapshot,
                    after,
                })
                .query(&self.filters),
            false,
            MAX_LINE,
        )
    }
}

fn open_watch(
    request: reqwest::blocking::RequestBuilder,
    queue_snapshot: bool,
    line_limit: u64,
) -> Result<()> {
    let response = request
        .header(ACCEPT, "text/event-stream")
        .send()
        .map_err(|_| anyhow::anyhow!("could not open activity stream"))?;
    let status = response.status();
    if !status.is_success() {
        let rejection = anyhow!("Shunt activity request rejected (HTTP {})", status.as_u16());
        if queue_snapshot && status == StatusCode::CONFLICT && is_actor_snapshot_limit(response) {
            return Err(rejection.context(
                "The actor queue exceeds the snapshot limit. Retry with `--snapshot --state STATE_UUID` to establish a smaller queue. `shunt --instance INSTANCE workflow watch --queue --after 0` replays only visible history and may omit already-routed issues.",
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
    copy_frames(BufReader::new(response), io::stdout().lock(), line_limit)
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

fn copy_frames(mut input: impl BufRead, mut output: impl Write, line_limit: u64) -> Result<()> {
    let mut line = String::new();
    let mut pending = None;
    loop {
        line.clear();
        let count = input
            .by_ref()
            .take(line_limit + 1)
            .read_line(&mut line)
            .context("activity stream interrupted")?;
        if count == 0 {
            ensure!(pending.is_none(), "incomplete activity frame");
            return Ok(());
        }
        ensure!(
            count as u64 <= line_limit && line.ends_with('\n'),
            "activity line incomplete or exceeds {} KiB",
            line_limit / 1024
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
    fn run_snapshot_accepts_maximum_escaped_title_and_description() {
        let text = "\u{1}".repeat(8192);
        let snapshot =
            serde_json::json!({"type":"snapshot","issue":{"title":text,"description":text}});
        let frame = format!("data: {snapshot}\n\n");
        assert!(frame.len() as u64 > MAX_LINE);
        let mut output = Vec::new();
        copy_frames(frame.as_bytes(), &mut output, MAX_RUN_LINE).unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&output).unwrap(), snapshot);
    }

    #[test]
    fn incomplete_or_oversized_frame_does_not_emit_a_checkpoint() {
        for input in [
            b"data: {\"type\":\"checkpoint\",\"through\":42}\n".to_vec(),
            vec![b'a'; MAX_LINE as usize + 1],
        ] {
            let mut output = Vec::new();
            assert!(copy_frames(input.as_slice(), &mut output, MAX_LINE).is_err());
            assert!(output.is_empty());
        }
    }
}
