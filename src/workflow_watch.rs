use std::io::{self, BufRead, BufReader, Read, Write};

use crate::store::{
    actor_activity::{QUALIFIED_RESUME_TOKEN_LEN, QualifiedActorEvent, QualifiedActorIssue},
    issue_changes::{IssueChange, RESUME_TOKEN_LEN as CHANGES_TOKEN_LEN},
};
use anyhow::{Context, Result, anyhow, ensure};
use clap::Args;
use reqwest::StatusCode;
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use crate::{
    client::Api,
    issue_reference::{self, ConfiguredProject, IssueReference, RunIssueScope},
};

// The server sends one JSON object per SSE frame. Bound the read even if a
// misconfigured loopback service never terminates a line.
const MAX_LINE: u64 = 64 * 1024;
// Two 8 KiB text fields can expand sixfold when JSON escapes control bytes.
const MAX_RUN_LINE: u64 = 128 * 1024;

const MAX_QUALIFIED_LINE: u64 = 256 * 1024;
const MAX_CHANGES_LINE: u64 = 2 * 1024;

#[allow(dead_code)] // Help describes the integration stream copied to stdout.
#[derive(Serialize, ts_rs::TS)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum IntegrationWatchFrame {
    #[serde(rename = "snapshot")]
    QueueSnapshot {
        issues: Vec<QualifiedActorIssue>,
        through: String,
    },
    #[serde(rename = "snapshot")]
    IssueSnapshot {
        issue: QualifiedActorIssue,
        through: String,
    },
    Page {
        events: Vec<QualifiedActorEvent>,
        more: bool,
        through: String,
    },
}

#[allow(dead_code)] // Help describes the validated frames copied to stdout.
#[derive(Serialize, ts_rs::TS)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ChangesWatchFrame {
    Opened { through: String },
    Change { event: IssueChange, through: String },
}

#[derive(Args)]
pub(crate) struct IssueWatch {
    /// Issue UUID, instance/project/number, or bare number in scope.
    #[arg(required_unless_present_any = ["queue", "changes"], conflicts_with = "queue")]
    issue: Option<IssueReference>,
    /// Follow issues routed to this integration in the selected project.
    #[arg(long)]
    queue: bool,
    /// Follow coarse changes to this issue or all issues in the selected project.
    #[arg(long, conflicts_with_all = ["queue", "snapshot", "state", "kind", "since", "until", "history_through"])]
    changes: bool,
    /// Print the current issue before following changes.
    #[arg(long)]
    snapshot: bool,
    /// Resume after a checkpoint. Use 0 for all visible history.
    #[arg(long, allow_negative_numbers = true)]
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
        ensure!(!self.changes, "--changes is unavailable for this request");
        ensure!(
            self.filters == IssueFilters::default(),
            "state, kind, and time filters are not supported on this issue watch"
        );
        let issue = self.single_issue()?;
        let mut scope = RunIssueScope::default();
        let (issue, project) = scope.operand_with_selector(issue, selected)?;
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
            MAX_RUN_LINE,
        )
    }

    pub(crate) fn run_for_user(
        &self,
        api: &Api,
        key: &str,
        selected: Option<&str>,
        instance_selected: bool,
    ) -> Result<()> {
        ensure!(!self.changes, "--changes is unavailable for this request");
        let issue = self.single_issue()?;
        let path = match (issue, selected) {
            (IssueReference::Id(id), None) if instance_selected => {
                format!("/v1/issues/{id}/activity")
            }
            _ => {
                let project = ConfiguredProject {
                    api,
                    owner_key: key,
                };
                let path = project.owner_scoped_issue_path(issue, selected)?;
                format!("{path}/activity")
            }
        };
        self.open_instance_watch(api, key, &path)
    }

    pub(crate) fn run_for_integration(
        &self,
        api: &Api,
        key: &str,
        selected: Option<&str>,
    ) -> Result<()> {
        ensure!(
            self.filters == IssueFilters::default(),
            "state, kind, and time filters are not supported on integration watches"
        );
        if self.changes {
            return self.open_changes(api, key, selected);
        }
        ensure!(
            !self.snapshot || self.after.is_none(),
            "resume with --after TOKEN without --snapshot"
        );
        ensure!(
            self.after.as_deref() != Some("0"),
            "use a fresh snapshot or resume with an opaque checkpoint"
        );
        let path = if self.queue {
            integration_queue_path(selected)?
        } else {
            let (issue, project) =
                issue_reference::selected_issue_project(self.single_issue()?, selected)?;
            issue_reference::project_path(&project, |project| {
                format!("/v1/projects/{project}/issues/{issue}/activity")
            })?
        };
        let mut request = api.get(&path, key);
        if let Some(token) = &self.after {
            request = request.header("last-event-id", token);
        }
        let response = stream_response(request).map_err(|error| {
            error.context("Open without --after for a fresh snapshot; resume with a checkpoint from the same project and watch target")
        })?;
        copy_watch_frames(
            BufReader::new(response),
            io::stdout().lock(),
            MAX_QUALIFIED_LINE,
            Some(QUALIFIED_RESUME_TOKEN_LEN),
        )
    }

    fn open_changes(&self, api: &Api, key: &str, selected: Option<&str>) -> Result<()> {
        let path = if let Some(issue) = self.issue.as_ref() {
            let (issue, project) = issue_reference::selected_issue_project(issue, selected)?;
            issue_reference::project_path(&project, |id| {
                format!("/v1/projects/{id}/issues/{issue}/changes")
            })?
        } else {
            let project = issue_reference::selected_project(selected)?;
            issue_reference::project_path(&project, |id| format!("/v1/projects/{id}/changes"))?
        };
        let mut request = api.get(&path, key);
        if let Some(token) = &self.after {
            ensure!(
                valid_token(token, CHANGES_TOKEN_LEN),
                "--changes needs an opaque checkpoint from the same watch"
            );
            request = request.header("last-event-id", token);
        }
        copy_watch_frames(
            BufReader::new(stream_response(request)?),
            io::stdout().lock(),
            MAX_CHANGES_LINE,
            Some(CHANGES_TOKEN_LEN),
        )
    }

    fn single_issue(&self) -> Result<&IssueReference> {
        self.issue
            .as_ref()
            .context("watch an individual issue with this key")
    }

    fn open_instance_watch(&self, api: &Api, key: &str, path: &str) -> Result<()> {
        let after = self
            .after
            .as_deref()
            .map(str::parse::<i64>)
            .transpose()
            .context("--after must be an activity sequence number")?;
        open_watch(
            api.get(path, key)
                .query(&Opening {
                    snapshot: self.snapshot,
                    after,
                })
                .query(&self.filters),
            MAX_LINE,
        )
    }
}

fn integration_queue_path(selected: Option<&str>) -> Result<String> {
    let project = issue_reference::selected_project(selected)?;
    issue_reference::project_path(&project, |project| {
        format!("/v1/projects/{project}/activity")
    })
}

/// Read one complete opening snapshot, then drop the open HTTP body without following.
pub(crate) fn integration_queue(api: &Api, key: &str, selected: Option<&str>) -> Result<()> {
    let path = integration_queue_path(selected)?;
    let mut response = stream_response(
        api.get(&path, key)
            .header(shunt_api::routed::QUEUE_TITLES_HEADER, "true")
            .timeout(std::time::Duration::from_secs(10)),
    )?;
    let mut reader = shunt_api::sse::Reader::new();
    let mut chunk = [0; 8192];
    loop {
        let n = response
            .read(&mut chunk)
            .context("could not read routed queue")?;
        ensure!(
            n > 0,
            "routed queue closed before returning a complete snapshot"
        );
        if let Some(frame) = reader.push(&chunk[..n])? {
            let shunt_api::routed::QueueOpening::Snapshot(queue) =
                serde_json::from_slice(&frame.data).context("invalid routed queue snapshot")?;
            drop(response);
            return super::print_json(&serde_json::to_vec(&queue)?);
        }
    }
}

fn open_watch(request: reqwest::blocking::RequestBuilder, line_limit: u64) -> Result<()> {
    copy_frames(
        BufReader::new(stream_response(request)?),
        io::stdout().lock(),
        line_limit,
    )
}

fn stream_response(
    request: reqwest::blocking::RequestBuilder,
) -> Result<reqwest::blocking::Response> {
    let response = request
        .header(ACCEPT, "text/event-stream")
        .send()
        .map_err(|_| anyhow::anyhow!("could not open activity stream"))?;
    let status = response.status();
    if !status.is_success() {
        let status_code = status.as_u16();
        if status == StatusCode::CONFLICT {
            // The qualified queue refuses large snapshots rather than truncating.
            let mut reason = String::new();
            let _ = response.take(256).read_to_string(&mut reason);
            if matches!(
                reason.as_str(),
                "qualified actor snapshot exceeds 8192 project and grant route candidates"
                    | "qualified actor snapshot exceeds 1024 matching issues"
                    | "qualified activity frame exceeds its byte limit"
            ) {
                return Err(anyhow!(
                    "Shunt activity request rejected (HTTP {status_code}): queue snapshot exceeds its limit"
                ));
            }
        }
        return Err(anyhow!(
            "Shunt activity request rejected (HTTP {status_code})"
        ));
    }
    ensure!(
        response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.split(';').next() == Some("text/event-stream")),
        "expected a Shunt activity stream"
    );
    Ok(response)
}

fn copy_frames(input: impl BufRead, output: impl Write, line_limit: u64) -> Result<()> {
    copy_watch_frames(input, output, line_limit, None)
}

fn copy_watch_frames(
    mut input: impl BufRead,
    mut output: impl Write,
    line_limit: u64,
    checkpoint_len: Option<usize>,
) -> Result<()> {
    let mut token = None;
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
            ensure!(
                pending.is_none() && token.is_none(),
                "incomplete activity frame"
            );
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
        } else if let Some(expected_len) = checkpoint_len
            && let Some(id) = line.strip_prefix("id:")
        {
            let id = id.strip_prefix(' ').unwrap_or(id);
            ensure!(
                valid_token(id, expected_len) && token.is_none(),
                "invalid activity checkpoint"
            );
            token = Some(id.to_owned());
        } else if line.is_empty() {
            if let Some(mut message) = pending.take() {
                if checkpoint_len.is_some() {
                    let checkpoint = token.take().context("missing activity checkpoint")?;
                    message
                        .as_object_mut()
                        .unwrap()
                        .insert("through".into(), Value::String(checkpoint));
                }
                serde_json::to_writer(&mut output, &message)?;
                output.write_all(b"\n")?;
                output.flush()?;
            } else {
                ensure!(token.is_none(), "missing activity frame");
            }
        }
    }
}

fn valid_token(token: &str, expected_len: usize) -> bool {
    token.len() == expected_len
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qualified_checkpoint_is_emitted_only_with_a_complete_frame() {
        let token = "x".repeat(QUALIFIED_RESUME_TOKEN_LEN);
        let data = format!(
            r#"{{"type":"snapshot","issues":["{}"]}}"#,
            "x".repeat(70 * 1024)
        );
        for (frame, expected) in [
            (format!("id: {token}\ndata: {data}\n\n"), true),
            (format!("id: {token}\ndata: {data}\n"), false),
            (format!("data: {data}\n\n"), false),
        ] {
            let mut output = Vec::new();
            assert_eq!(
                copy_watch_frames(
                    frame.as_bytes(),
                    &mut output,
                    MAX_QUALIFIED_LINE,
                    Some(QUALIFIED_RESUME_TOKEN_LEN)
                )
                .is_ok(),
                expected
            );
            if expected {
                let decoded: Value = serde_json::from_slice(&output).unwrap();
                assert_eq!(decoded["through"], token);
            } else {
                assert!(output.is_empty());
            }
        }
    }

    #[test]
    fn interrupted_qualified_page_leaves_the_previous_checkpoint_reusable() {
        let old = "x".repeat(QUALIFIED_RESUME_TOKEN_LEN);
        let new = "y".repeat(QUALIFIED_RESUME_TOKEN_LEN);
        let previous = format!("id: {old}\ndata: {{\"type\":\"snapshot\",\"issues\":[]}}\n\n");
        let partial = format!("id: {new}\ndata: {{\"type\":\"page\",\"events\":[]}}\n");
        let interrupted = std::io::BufReader::new(
            previous
                .as_bytes()
                .chain(partial.as_bytes())
                .chain(ErrorReader),
        );
        let mut stdout = Vec::new();
        assert!(
            copy_watch_frames(
                interrupted,
                &mut stdout,
                MAX_QUALIFIED_LINE,
                Some(QUALIFIED_RESUME_TOKEN_LEN)
            )
            .is_err()
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&stdout).unwrap(),
            serde_json::json!({"type":"snapshot","issues":[],"through":old})
        );
    }

    struct ErrorReader;
    impl std::io::Read for ErrorReader {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("transport lost"))
        }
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
