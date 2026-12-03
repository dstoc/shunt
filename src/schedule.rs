//! Commands for the local, single-schedule tracer.
use crate::{client, print_json, secret};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq, clap::Args)]
#[serde(deny_unknown_fields)]
pub struct Definition {
    #[arg(long)]
    pub expression: String,
    #[arg(long)]
    pub timezone: String,
    #[arg(long)]
    pub task: String,
    #[arg(long)]
    pub workflow_revision: Option<u32>,
}

#[derive(Subcommand)]
pub enum Command {
    /// Install a timer pinned to the initial state of the selected workflow revision.
    Create(Definition),
    Show,
    /// Request one occurrence. Keep the request ID to recover a lost response.
    Trigger(Trigger),
    /// Read the immutable receipt for a UTC epoch minute.
    Receipt {
        utc_minute: i64,
    },
    /// Change timer or operator state using the revision from show.
    Set {
        action: Action,
        #[arg(long)]
        base_revision: i64,
    },
}

#[derive(Clone, Copy, Deserialize, Serialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Enable,
    Disable,
    Pause,
    Resume,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Control {
    pub action: Action,
    pub base_revision: i64,
}

#[derive(Deserialize, Serialize, clap::Args)]
#[serde(deny_unknown_fields)]
pub struct Trigger {
    #[arg(long)]
    pub request_id: Uuid,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct TriggerReceipt {
    pub request_id: Uuid,
    pub issue_id: Uuid,
}

pub fn execute(server: &str, cmd: Command) -> anyhow::Result<()> {
    let api = client::Api::new(server)?;
    let key = secret("SHUNT_USER_KEY")?;
    let request = match cmd {
        Command::Create(body) => api.post("/v1/schedule", &key, &body),
        Command::Show => api.get("/v1/schedule", &key),
        Command::Trigger(body) => api.post("/v1/schedule/trigger", &key, &body),
        Command::Receipt { utc_minute } => {
            api.get(&format!("/v1/schedule/receipts/{utc_minute}"), &key)
        }
        Command::Set {
            action,
            base_revision,
        } => api.post(
            "/v1/schedule/control",
            &key,
            &Control {
                action,
                base_revision,
            },
        ),
    };
    print_json(&client::request(request)?)
}
