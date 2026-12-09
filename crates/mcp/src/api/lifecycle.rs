//! Version-fenced management of known issues and proposals.
use super::*;
use shunt_api::issues::{IssueVersion, Review, ReviewDecision};

const PARK: &str = "park_issue";
const RESUME: &str = "resume_issue";
const REVIEW: &str = "review_issue_proposal";
const UNKNOWN: &str =
    "Issue update outcome unknown. Inspect current state before deciding whether to act again.";

pub(crate) fn recognized(name: &str) -> bool {
    matches!(name, PARK | RESUME | REVIEW)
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

pub(super) fn tools() -> [Value; 3] {
    [
        (PARK, "Park an established issue at its observed version. Withdraws any active claim without a strike. Requires park-issue."),
        (RESUME, "Resume eligible work at its observed version. This does not bypass other blockers or guarantee a run. Requires park-issue."),
        (REVIEW, "Approve or reject a known pending issue proposal at its observed version. This records a decision, not a proposal search. Requires review-proposals."),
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
        let mut t = tool(name, description, schema(props, &required), false);
        t["annotations"]["idempotentHint"] = json!(false);
        t
    })
}
