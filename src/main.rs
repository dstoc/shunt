mod artifacts;
mod auth;
mod backup;
mod client;
mod executor;
mod issue_comments;
mod issue_edit;
mod issue_list;
mod pending_attempt;
mod recovery;
mod restore;
mod server;
mod store;
mod supervisor;
mod workflow_watch;

use std::ffi::OsString;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use shunt::protocol::{
    ChangeDuplicate, ConfirmHandoff, CreateIssue, ProposeChild, Review, ReviewDecision, TakeAction,
};
use uuid::Uuid;

mod usage_export;

#[derive(Parser)]
#[command(version, about = "Self-hosted work orchestration")]
struct Cli {
    /// Shunt API origin for client commands.
    #[arg(
        long,
        env = "SHUNT_SERVER",
        default_value = "http://127.0.0.1:3000",
        global = true
    )]
    server: String,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Serve(server::Options),
    /// Inspect or release the restored copy's dispatch hold.
    Restore {
        #[command(subcommand)]
        command: Restore,
    },
    /// Publish and retrieve issue evidence with the direct user key.
    Artifact {
        #[command(subcommand)]
        command: artifacts::Command,
    },
    /// Maintain an offline single-database backup.
    Backup {
        #[command(subcommand)]
        command: backup::Command,
    },
    Usage {
        #[command(subcommand)]
        command: usage_export::Command,
    },
    Runner(executor::CommandConfig),
    /// Receive one assignment on stdin and execute it.
    Executor(executor::CommandConfig),
    /// Inspect or follow workflow state, or take an action with the external actor key.
    Workflow {
        #[command(subcommand)]
        command: Workflow,
    },
    /// Operate on an admitted attempt with its run key.
    Run {
        #[command(subcommand)]
        command: RunCommand,
    },
    Issue {
        #[command(subcommand)]
        command: Issue,
    },
}

#[derive(Subcommand)]
enum Restore {
    Status,
    Activate {
        restore_id: Uuid,
        #[arg(long, required = true)]
        original_fenced: bool,
    },
}

#[derive(Subcommand)]
enum Workflow {
    /// Follow one issue as newline-delimited JSON.
    Watch(workflow_watch::Watch),
    Inspect {
        id: Uuid,
    },
    Take {
        id: Uuid,
        action: String,
        /// Immutable file or folder version required by this action.
        #[arg(long)]
        evidence_version: Option<Uuid>,
        #[arg(long)]
        base_version: i64,
    },
}

#[derive(Subcommand)]
enum RunCommand {
    Inspect {
        id: Uuid,
    },
    Take {
        id: Uuid,
        action: String,
        #[arg(long)]
        execution_id: Uuid,
        #[arg(long)]
        base_version: i64,
        #[arg(long)]
        evidence_version: Option<Uuid>,
    },
    Propose {
        id: Uuid,
        #[arg(long)]
        execution_id: Uuid,
        #[arg(long)]
        task: String,
        #[arg(long)]
        requested_state: Option<String>,
        #[arg(long)]
        blocks_parent: bool,
        #[arg(long, default_value_t=Uuid::new_v4())]
        request_id: Uuid,
    },
    Handoff {
        id: Uuid,
        #[arg(long)]
        execution_id: Uuid,
        #[arg(long)]
        base_version: i64,
    },
}

#[derive(Subcommand)]
enum Issue {
    /// List or search issues as the direct owner.
    List(issue_list::IssueList),
    /// Append a comment as the direct owner.
    Comment {
        id: Uuid,
        #[command(flatten)]
        comment: issue_comments::AppendComment,
    },
    /// Read one page of comments as the direct owner.
    Comments {
        id: Uuid,
        #[command(flatten)]
        page: issue_comments::ListComments,
    },
    /// Replace the task at an observed version as the direct owner.
    Edit {
        id: Uuid,
        #[command(flatten)]
        edit: issue_edit::EditIssue,
    },
    /// Cancel the issue's unadmitted assignment as the direct owner.
    Cancel(pending_attempt::PendingAttempt),
    /// Resume an assignment canceled by the direct owner.
    Resume(pending_attempt::PendingAttempt),
    Approve {
        id: Uuid,
        #[arg(long)]
        base_version: i64,
    },
    Reject {
        id: Uuid,
        #[arg(long)]
        base_version: i64,
    },
    Create {
        #[arg(long)]
        task: String,
        /// Pin the issue to an installed workflow revision.
        #[arg(long)]
        workflow_revision: Option<u32>,
        /// Existing prerequisite, repeatable.
        #[arg(long)]
        blocked_by: Vec<Uuid>,
        /// Existing issue that depends on this new issue, repeatable.
        #[arg(long)]
        blocks: Vec<Uuid>,
        /// Direct duplicate target of the new issue.
        #[arg(long)]
        duplicate_of: Option<Uuid>,
        /// Reuse this ID when retrying the same create across CLI invocations.
        #[arg(long, default_value_t = Uuid::new_v4())]
        request_id: Uuid,
    },
    /// Edit a direct prerequisite with the direct user key.
    Blocker {
        #[command(subcommand)]
        command: Blocker,
    },
    /// Set, move, or remove a declared duplicate relation with the direct user key.
    Duplicate {
        #[command(subcommand)]
        command: Duplicate,
    },
    /// Inspect recorded usage for one exact issue attempt.
    Usage {
        id: Uuid,
        #[arg(long)]
        run: Uuid,
    },
    /// Show an issue or read one of its attempts.
    Show {
        /// Opaque issue UUID. For issue number N, run `shunt issue list --number N` against the same server.
        #[arg(value_name = "ISSUE_ID", value_parser = parse_issue_id)]
        id: Uuid,
        /// Inspect one attempt, including its ordered log chunks.
        #[arg(long)]
        run: Option<Uuid>,
    },
}

#[derive(Subcommand)]
enum Blocker {
    Add(BlockerArgs),
    Remove(BlockerArgs),
}

#[derive(clap::Args)]
struct BlockerArgs {
    dependent: Uuid,
    prerequisite: Uuid,
    /// Use the key for this admitted run.
    #[arg(long, requires = "execution_id")]
    run_id: Option<Uuid>,
    /// The ID presented at start admission.
    #[arg(long, requires = "run_id")]
    execution_id: Option<Uuid>,
}

#[derive(Subcommand)]
enum Duplicate {
    Add { issue: Uuid, target: Uuid },
    Move { issue: Uuid, from: Uuid, to: Uuid },
    Remove { issue: Uuid, target: Uuid },
}

fn secret(name: &str) -> Result<String> {
    std::env::var(name).with_context(|| format!("configure {name} in the environment"))
}

fn path() -> OsString {
    std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into())
}

fn parse_issue_id(value: &str) -> Result<Uuid, &'static str> {
    Uuid::parse_str(value).map_err(|_| {
        "expected an issue UUID. For issue number N, run `shunt issue list --number N` against the same server."
    })
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Artifact { command } => command.run(&cli.server),
        Command::Backup { command } => command.run(),
        Command::Serve(options) => tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?
            .block_on(server::serve(options)),
        Command::Restore { command } => {
            let api = client::Api::new(&cli.server)?;
            let key = secret("SHUNT_USER_KEY")?;
            let path = "/v1/restore";
            let bytes = match command {
                Restore::Status => client::request(api.get(path, &key))?,
                Restore::Activate { restore_id, original_fenced } => {
                    client::request_restore_activation(api.post(
                        path, &key, &serde_json::json!({ "restore_id": restore_id, "original_fenced": original_fenced }),
                    ))?
                }
            };
            print_json(&bytes)
        }
        Command::Usage { command } => command.run(&cli.server),
        Command::Runner(config) => client::runner(&cli.server, config),
        Command::Executor(config) => executor::execute(&cli.server, config),
        Command::Workflow { command } => {
            let api = client::Api::new(&cli.server)?;
            let key = secret("SHUNT_EXTERNAL_KEY")?;
            let bytes = match command {
                Workflow::Watch(watch) => return watch.run(&api, &key),
                Workflow::Inspect { id } => {
                    client::request(api.get(&format!("/v1/issues/{id}/workflow"), &key))?
                }
                Workflow::Take {
                    id,
                    action,
                    base_version,
                    evidence_version,
                } => {
                    anyhow::ensure!(
                        shunt::workflow::valid_id(&action),
                        "invalid workflow action ID"
                    );
                    client::request(api.post(
                        &format!("/v1/issues/{id}/workflow/{action}"),
                        &key,
                        &TakeAction {
                            base_version,
                            evidence_version,
                        },
                    ))
                    .context("transition failed; inspect the workflow again")?
                }
            };
            print_json(&bytes)
        }
        Command::Run { command } => {
            let api = client::Api::new(&cli.server)?;
            let key = secret("SHUNT_RUN_KEY")?;
            let request = match command {
                RunCommand::Inspect { id } => api.get(&format!("/v1/runs/{id}/workflow"), &key),
                RunCommand::Take {
                    id,
                    action,
                    execution_id,
                    base_version,
                    evidence_version,
                } => {
                    anyhow::ensure!(
                        shunt::workflow::valid_id(&action),
                        "invalid workflow action ID"
                    );
                    api.post(
                        &format!("/v1/runs/{id}/workflow/{action}"),
                        &key,
                        &shunt::protocol::ExecutionReport {
                            execution_id,
                            report: TakeAction {
                                base_version,
                                evidence_version,
                            },
                        },
                    )
                }
                RunCommand::Propose {
                    id,
                    execution_id,
                    task,
                    requested_state,
                    blocks_parent,
                    request_id,
                } => api.post(
                    &format!("/v1/runs/{id}/proposals"),
                    &key,
                    &ProposeChild {
                        task,
                        execution_id,
                        request_id,
                        requested_state: requested_state.map(Into::into),
                        blocks_parent,
                    },
                ),
                RunCommand::Handoff {
                    id,
                    execution_id,
                    base_version,
                } => api.post(
                    &format!("/v1/runs/{id}/handoff"),
                    &key,
                    &ConfirmHandoff {
                        execution_id,
                        base_version,
                    },
                ),
            };
            print_json(&client::request(request)?)
        }
        Command::Issue { command } => {
            let api = client::Api::new(&cli.server)?;
            let key = secret(match &command {
                Issue::Blocker {
                    command: Blocker::Add(args) | Blocker::Remove(args),
                } if args.run_id.is_some() => "SHUNT_RUN_KEY",
                _ => "SHUNT_USER_KEY",
            })?;
            let bytes = match command {
                Issue::List(query) => client::request(api.get("/v1/issues", &key).query(&query))?,
                Issue::Comment { id, comment } => {
                    client::request(api.post(&format!("/v1/issues/{id}/comments"), &key, &comment))
                        .with_context(|| {
                            format!("comment failed. Inspect with `shunt issue show {id}`")
                        })?
                }
                Issue::Comments { id, page } => client::request(
                    api.get(&format!("/v1/issues/{id}/comments"), &key)
                        .query(&page),
                )?,
                Issue::Edit { id, edit } => {
                    client::request(
                        api.request(reqwest::Method::PATCH, &format!("/v1/issues/{id}"), &key)
                            .json(&edit),
                    )
                    .with_context(|| {
                        format!("edit failed. Inspect with `shunt issue show {id}`")
                    })?;
                    return Ok(());
                }
                Issue::Cancel(ref args) | Issue::Resume(ref args) => {
                    let action = if matches!(command, Issue::Cancel(_)) {
                        pending_attempt::PendingAction::Cancel
                    } else {
                        pending_attempt::PendingAction::Resume
                    };
                    let id = args.id;
                    let run = args.run;
                    let operation = action.name();
                    client::request(api.post(
                        &format!("/v1/issues/{id}/runs/{run}/{operation}"),
                        &key,
                        &pending_attempt::AttemptVersion {
                            base_version: args.base_version,
                        },
                    ))
                    .with_context(|| {
                        let rule = match action {
                            pending_attempt::PendingAction::Cancel => {
                                "Only unadmitted assignments can be canceled."
                            }
                            pending_attempt::PendingAction::Resume => {
                                "Only the current owner-canceled assignment can be resumed."
                            }
                        };
                        format!("{operation} failed. {rule} Inspect with `shunt issue show {id}`")
                    })?;
                    return Ok(());
                }
                Issue::Approve { id, base_version } | Issue::Reject { id, base_version } => {
                    let decision = if matches!(command, Issue::Approve { .. }) {
                        ReviewDecision::Approve
                    } else {
                        ReviewDecision::Reject
                    };
                    client::request(api.post(
                        &format!("/v1/issues/{id}/review"),
                        &key,
                        &Review {
                            base_version,
                            decision,
                        },
                    ))?;
                    return Ok(());
                }
                Issue::Create {
                    task,
                    workflow_revision,
                    request_id,
                    blocked_by,
                    blocks,
                    duplicate_of,
                } => {
                    let body = CreateIssue {
                        task,
                        workflow_revision,
                        duplicate_of,
                        request_id,
                        blocked_by: blocked_by.into_iter().collect(),
                        blocks: blocks.into_iter().collect(),
                    };
                    client::request(api.post("/v1/issues", &key, &body))?
                }
                Issue::Blocker { command } => {
                    let (method, args) = match command {
                        Blocker::Add(args) => (reqwest::Method::PUT, args),
                        Blocker::Remove(args) => (reqwest::Method::DELETE, args),
                    };
                    let request = api.request(
                        method,
                        &format!(
                            "/v1/issues/{}/blockers/{}",
                            args.dependent, args.prerequisite
                        ),
                        &key,
                    );
                    let request =
                        if let (Some(run), Some(execution)) = (args.run_id, args.execution_id) {
                            request.query(&[("run_id", run), ("execution_id", execution)])
                        } else {
                            request
                        };
                    client::request(request)?;
                    return Ok(());
                }
                Issue::Duplicate { command } => {
                    let (issue, edit) = match command {
                        Duplicate::Add { issue, target } => {
                            (issue, ChangeDuplicate::Add { target })
                        }
                        Duplicate::Move { issue, from, to } => {
                            (issue, ChangeDuplicate::Move { from, to })
                        }
                        Duplicate::Remove { issue, target } => {
                            (issue, ChangeDuplicate::Remove { target })
                        }
                    };
                    client::request(api.post(
                        &format!("/v1/issues/{issue}/duplicate"),
                        &key,
                        &edit,
                    ))?;
                    return Ok(());
                }
                Issue::Usage { id, run } => {
                    client::request(api.get(&format!("/v1/issues/{id}/runs/{run}/usage"), &key))?
                }
                Issue::Show { id, run } => {
                    let path = match run {
                        Some(run) => format!("/v1/issues/{id}/runs/{run}"),
                        None => format!("/v1/issues/{id}"),
                    };
                    client::request(api.get(&path, &key))?
                }
            };
            print_json(&bytes)
        }
    }
}

fn print_json(bytes: &[u8]) -> Result<()> {
    let value: serde_json::Value = serde_json::from_slice(bytes)?;
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}
