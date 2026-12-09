//! Version-fenced management of known issues and proposals.
use super::*;
use shunt_api::issues::{DirectMove, IssueVersion, Review, ReviewDecision};

const PARK: &str = "park_issue";
const RESUME: &str = "resume_issue";
const MOVE: &str = "direct_move_issue";
const REVIEW: &str = "review_issue_proposal";
const UNKNOWN: &str =
    "Issue update outcome unknown. Inspect current state before deciding whether to act again.";

pub(crate) fn recognized(name: &str) -> bool {
    matches!(name, PARK | RESUME | REVIEW | MOVE)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Known {
    project: String,
    issue: String,
    base_version: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Proposal {
    project: String,
    issue: String,
    base_version: i64,
    decision: ReviewDecision,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveIssue {
    project: String,
    issue: String,
    base_version: i64,
    state: Uuid,
    workflow_id: Option<Uuid>,
}

impl Api {
    pub(super) async fn lifecycle_call(&self, name: &str, args: Value) -> Result<Value> {
        let request = match name {
            PARK | RESUME => {
                let Known {
                    project,
                    issue,
                    base_version,
                } = parse(args)?;
                ensure!(
                    base_version > 0,
                    "expected an observed positive issue version"
                );
                let op = if name == PARK { "park" } else { "resume" };
                self.request(
                    Method::POST,
                    format!("{}/{op}", self.issue(&project, &issue)?),
                )
                .json(&IssueVersion { base_version })
            }
            REVIEW => {
                let Proposal {
                    project,
                    issue,
                    base_version,
                    decision,
                } = parse(args)?;
                ensure!(
                    base_version > 0,
                    "expected an observed positive issue version"
                );
                self.request(
                    Method::POST,
                    format!("{}/review", self.issue(&project, &issue)?),
                )
                .json(&Review {
                    base_version,
                    decision,
                })
            }
            MOVE => {
                let MoveIssue {
                    project,
                    issue,
                    base_version,
                    state,
                    workflow_id,
                } = parse(args)?;
                ensure!(
                    base_version > 0,
                    "expected an observed positive issue version"
                );
                ensure!(
                    !state.is_nil() && !workflow_id.is_some_and(|id| id.is_nil()),
                    "expected non-nil destination state and workflow UUIDs"
                );
                self.request(
                    Method::POST,
                    format!("{}/move", self.issue(&project, &issue)?),
                )
                .json(&DirectMove {
                    base_version,
                    state,
                    workflow_id,
                })
            }
            _ => unreachable!("only recognized lifecycle tools reach this dispatcher"),
        };
        let code = request
            .send()
            .await
            .map_err(|_| anyhow::anyhow!(UNKNOWN))?
            .status();
        if code == reqwest::StatusCode::NO_CONTENT {
            return Ok(json!({"acknowledged":true}));
        }
        if code == reqwest::StatusCode::CONFLICT {
            bail!(
                "Shunt rejected the issue update (HTTP 409). Inspect current state before deciding whether to act again."
            );
        }
        if code.is_server_error() || code.is_success() {
            bail!("{UNKNOWN} (HTTP {})", code.as_u16());
        }
        bail!("Shunt rejected the request (HTTP {})", code.as_u16());
    }
}

pub(super) fn tools() -> [Value; 4] {
    [
        (PARK, "Park an established issue at its observed version. Withdraws any active claim without a strike. Requires park-issue."),
        (RESUME, "Resume eligible work at its observed version. This does not bypass other blockers or guarantee a run. Requires park-issue."),
        (REVIEW, "Approve or reject a known pending issue proposal at its observed version. This records a decision, not a proposal search. Requires review-proposals."),
        (MOVE, "Move an approved issue directly to a different state at its observed version. This is not a named workflow transition and can revoke an active claim. If omitted, the workflow is unchanged. Requires direct-move."),
    ]
    .map(|(name, description)| {
        let mut props = json!({
            "project": {"type":"string","description":"Project ID within this connection's instance."},
            "issue": {"type":"string","description":"Bare issue number as a string, or issue UUID."},
            "base_version": {"type":"integer","minimum":1,"description":"Observed issue version."}
        });
        let mut required = vec!["project", "issue", "base_version"];
        if name == REVIEW {
            props["decision"] = json!({"type":"string","enum":["approve","reject"]});
            required.push("decision");
        }
        if name == MOVE {
            props["state"] = json!({"type":"string","format":"uuid","description":"Destination state ID."});
            props["workflow_id"] = json!({"type":"string","format":"uuid","description":"Destination workflow ID, if switching workflows."});
            required.push("state");
        }
        let mut t = tool(name, description, schema(props, &required), false);
        t["annotations"]["idempotentHint"] = json!(false);
        t
    })
}
