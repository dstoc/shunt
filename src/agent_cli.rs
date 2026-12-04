use anyhow::Result;
use shunt::protocol::TakeClaimAction;
use uuid::Uuid;

use crate::store::agent_work::{Act, Claim};
use crate::{client, print_json, secret};

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// List eligible issues for this agent.
    Queue,
    /// Claim the selected candidate from the queue.
    Claim {
        #[arg(long)]
        candidate: String,
        #[arg(long, default_value_t=Uuid::new_v4())]
        request_id: Uuid,
    },
    /// Read the task and current workflow for one live claim.
    Inspect { claim: Uuid },
    /// Take an action with a live claim.
    Take {
        claim: Uuid,
        action: String,
        #[arg(long)]
        base_version: i64,
        #[arg(long)]
        workflow_revision: u32,
        /// Current artifact version for one gate. Repeat in definition order.
        #[arg(long = "evidence-version")]
        evidence_versions: Vec<Uuid>,
    },
    /// Inspect an agent run as its owner.
    History { run: Uuid },
    /// Cancel an agent run on the configured runner as its direct owner.
    Cancel { run: Uuid },
}

impl Command {
    pub(crate) fn run(self, endpoint: &str) -> Result<()> {
        let api = client::Api::new(endpoint)?;
        match self {
            Self::History { run } => {
                return print_json(&client::request(
                    api.get(&format!("/v1/agents/{run}"), &secret("SHUNT_USER_KEY")?),
                )?);
            }
            Self::Cancel { run } => {
                client::request(api.post(
                    &format!("/v1/agents/{run}/cancel"),
                    &secret("SHUNT_USER_KEY")?,
                    &(),
                ))?;
                return Ok(());
            }
            _ => {}
        }
        let key = secret("SHUNT_RUN_KEY")?;
        let run = Uuid::parse_str(&std::env::var("SHUNT_AGENT_RUN")?)?;
        let execution_id = Uuid::parse_str(&std::env::var("SHUNT_AGENT_EXECUTION")?)?;
        let route = format!("/v1/agents/{run}");
        let request = match self {
            Self::Queue => api
                .get(&format!("{route}/queue"), &key)
                .query(&[("execution_id", execution_id)]),
            Self::Claim {
                candidate,
                request_id,
            } => api.post(
                &format!("{route}/claims"),
                &key,
                &Claim {
                    execution_id,
                    request: request_id,
                    candidate: serde_json::from_str(&candidate)?,
                },
            ),
            Self::Inspect { claim } => api
                .get(&format!("{route}/claims/{claim}/workflow"), &key)
                .query(&[("execution_id", execution_id)]),
            Self::Take {
                claim,
                action,
                base_version,
                workflow_revision,
                evidence_versions,
            } => api.post(
                &format!("{route}/claims/{claim}/action"),
                &key,
                &Act {
                    execution_id,
                    action,
                    body: TakeClaimAction {
                        base_version,
                        workflow_revision,
                        evidence_versions,
                    },
                },
            ),
            Self::History { .. } | Self::Cancel { .. } => unreachable!(),
        };
        print_json(&client::request_action(request)?)
    }
}
