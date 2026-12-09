//! Run and usage tools expose an explicit allowlist, even if the upstream
//! API later sends additional fields.
use super::{Api, Method, Result, Value, ensure, json, parse, schema, tool};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const LIST_RUNS: &str = "list_runs";
const SHOW_RUN: &str = "show_run";
const LIST_USAGE: &str = "list_run_usage";
const SHOW_USAGE: &str = "show_run_usage";
const MAX_CURSOR: usize = 4096;

pub(crate) fn recognized(name: &str) -> bool {
    matches!(name, LIST_RUNS | SHOW_RUN | LIST_USAGE | SHOW_USAGE)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListRuns {
    project: String,
    cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Show {
    project: String,
    run: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListUsage {
    project: String,
    since: i64,
    until: i64,
    cursor: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Page<T> {
    items: Vec<T>,
    next_cursor: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Run {
    run_id: Uuid,
    workflow_id: Uuid,
    state_id: Uuid,
    model: String,
    effort: String,
    status: RunStatus,
    registered_at: i64,
    started_at: Option<i64>,
    settled_at: Option<i64>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum RunStatus {
    Assigned,
    Running,
    Finished,
    Cancelled,
    Interrupted,
    NotStarted,
}

#[derive(Deserialize, Serialize)]
struct RunDetail {
    #[serde(flatten)]
    run: Run,
    claims: Vec<Claim>,
    claims_truncated: bool,
}

#[derive(Deserialize, Serialize)]
struct Claim {
    issue_id: Uuid,
    number: i64,
    outcome: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Usage {
    run_id: Uuid,
    model: String,
    effort: String,
    settled_at: i64,
    counters: Option<Counters>,
}

#[derive(Deserialize, Serialize)]
struct Counters {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
}

fn check_cursor(cursor: Option<&str>) -> Result<()> {
    ensure!(
        cursor.is_none_or(|s| {
            !s.is_empty() && s.len() <= MAX_CURSOR && s.bytes().all(|b| b.is_ascii_graphic())
        }),
        "invalid cursor"
    );
    Ok(())
}

impl Api {
    fn runs(&self, project: &str) -> Result<String> {
        Ok(format!("{}/runs", self.project(project)?))
    }

    async fn run_read(&self, name: &str, arguments: Value) -> Result<Value> {
        match name {
            LIST_RUNS => {
                let ListRuns { project, cursor } = parse(arguments)?;
                check_cursor(cursor.as_deref())?;
                let mut request = self.request(Method::GET, self.runs(&project)?);
                if let Some(cursor) = cursor {
                    request = request.query(&[("cursor", cursor)]);
                }
                self.send_projection::<Page<Run>>(request).await
            }
            SHOW_RUN | SHOW_USAGE => {
                let Show { project, run } = parse(arguments)?;
                let run = Uuid::parse_str(&run)
                    .ok()
                    .filter(|id| !id.is_nil() && id.to_string().eq_ignore_ascii_case(&run))
                    .ok_or_else(|| anyhow::anyhow!("expected a run UUID"))?;
                let path = format!("{}/{run}", self.runs(&project)?);
                if name == SHOW_RUN {
                    self.send_projection::<RunDetail>(self.request(Method::GET, path))
                        .await
                } else {
                    self.send_projection::<Usage>(
                        self.request(Method::GET, format!("{path}/usage")),
                    )
                    .await
                }
            }
            LIST_USAGE => {
                let ListUsage {
                    project,
                    since,
                    until,
                    cursor,
                } = parse(arguments)?;
                ensure!(since < until, "usage window requires since before until");
                check_cursor(cursor.as_deref())?;
                let mut request = self
                    .request(Method::GET, format!("{}/usage", self.runs(&project)?))
                    .query(&[("since", since), ("until", until)]);
                if let Some(cursor) = cursor {
                    request = request.query(&[("cursor", cursor)]);
                }
                self.send_projection::<Page<Usage>>(request).await
            }
            _ => unreachable!("only recognized run tools reach this dispatcher"),
        }
    }
}

pub(super) async fn call(api: &Api, name: &str, arguments: Value) -> Result<Value> {
    api.run_read(name, arguments).await
}

pub(super) fn tools() -> [Value; 4] {
    let project =
        json!({"type":"string","description":"Project ID within this connection's instance."});
    let run = json!({"type":"string","format":"uuid","description":"Run UUID."});
    let cursor = json!({"type":"string","minLength":1,"maxLength":MAX_CURSOR,
        "description":"Continue the same query using its next_cursor unchanged."});
    [
        tool(
            LIST_RUNS,
            "List active and settled runs in registration order, up to 32 per page. Requires read-runs.",
            schema(json!({"project":project,"cursor":cursor}), &["project"]),
            true,
        ),
        tool(
            SHOW_RUN,
            "Read a run and up to 32 claim outcomes. The result marks a truncated list of claims. Requires read-runs.",
            schema(json!({"project":project,"run":run}), &["project", "run"]),
            true,
        ),
        tool(
            LIST_USAGE,
            "List numeric usage for up to 32 settled runs in the given window. Requires read-usage.",
            schema(
                json!({
                    "project":project,
                    "since":{"type":"integer","description":"Inclusive Unix timestamp in seconds."},
                    "until":{"type":"integer","description":"Exclusive Unix timestamp in seconds; must be greater than since."},
                    "cursor":cursor
                }),
                &["project", "since", "until"],
            ),
            true,
        ),
        tool(
            SHOW_USAGE,
            "Read numeric usage for one settled run. Unknown counters are null. Requires read-usage.",
            schema(json!({"project":project,"run":run}), &["project", "run"]),
            true,
        ),
    ]
}
