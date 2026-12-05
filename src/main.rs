mod agent_cli;
mod artifacts;
mod auth;
mod backup;
mod cli_config;
mod client;
mod executor;
mod issue_comments;
mod issue_edit;
mod issue_list;
mod issue_reference;
mod owner_context;
mod owner_journal;
mod project_pause;
mod recovery;
mod restore;
mod server;
mod store;
mod supervisor;
mod workflow_watch;

use std::ffi::OsString;

use anyhow::{Context, Result};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use issue_reference::{ConfiguredProject, IssueReference};
use shunt::protocol::{
    ChangeDuplicate, ConfirmHandoff, CreateIssue, DirectMove, ExternalAction, LifecycleAction,
    ProposeChild, Review, ReviewDecision, TakeClaimAction,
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
        hide_env_values = true,
        default_value = "http://127.0.0.1:3000",
        global = true
    )]
    server: String,
    /// Select a project by exact name or ID for context, usage export, and supported issue and project commands.
    #[arg(long)]
    project: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Serve(server::Options),
    Agent {
        #[command(subcommand)]
        command: agent_cli::Command,
    },
    /// Show the effective API origin and which client keys are set.
    Config(cli_config::Options),
    /// Maintain scoped launch context with the direct user key.
    #[command(
        after_help = "To select a project by exact name or ID, put --project before context.\n\n  shunt --project 'Ops / West' context list"
    )]
    Context {
        #[command(subcommand)]
        command: owner_context::Command,
    },
    /// Maintain the live state journal with the direct user key.
    Journal {
        #[command(subcommand)]
        command: owner_journal::Command,
    },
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
    /// Manage projects and control pickup in the configured project.
    Project {
        #[command(subcommand)]
        command: project_pause::Command,
    },
    Runner(client::RunnerConfig),
    /// Receive one assignment on stdin and execute it.
    Execute(executor::CommandConfig),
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
    /// Read or edit a workflow definition with the direct user key.
    Definition {
        #[command(subcommand)]
        command: WorkflowDefinitionCommand,
    },
    /// Follow one issue as newline-delimited JSON.
    Watch(workflow_watch::Watch),
    Inspect {
        id: Uuid,
    },
    Take {
        id: Uuid,
        action: String,
        /// Current artifact version for one gate. Repeat in definition order.
        #[arg(long = "evidence-version")]
        evidence_versions: Vec<Uuid>,
        #[arg(long)]
        base_version: i64,
        #[arg(long)]
        workflow_revision: u32,
        #[arg(long)]
        route_decision: Uuid,
    },
}

#[derive(Subcommand)]
enum WorkflowDefinitionCommand {
    /// Show the current definition, or one historical revision.
    Show {
        id: Uuid,
        #[arg(long)]
        revision: Option<u32>,
    },
    /// Create a shared workflow from a JSON definition.
    Create { file: std::path::PathBuf },
    /// Publish an edited JSON definition at its observed revision.
    Edit { id: Uuid, file: std::path::PathBuf },
    /// Retire an unused workflow at its observed revision.
    Retire {
        id: Uuid,
        #[arg(long)]
        base_revision: u32,
    },
}

impl WorkflowDefinitionCommand {
    fn run(self, endpoint: &str) -> Result<()> {
        use shunt::workflow_graph::{MAX_WORKFLOW_EDIT_BYTES, WorkflowDefinition};
        use std::io::{Read, Write};
        let api = client::Api::new(endpoint)?;
        let key = secret("SHUNT_USER_KEY")?;
        let request = match self {
            Self::Show { id, revision } => {
                let request = api.get(&format!("/v1/workflows/{id}"), &key);
                match revision {
                    Some(revision) => request.query(&[("revision", revision)]),
                    None => request,
                }
            }
            Self::Retire { id, base_revision } => {
                client::request_workflow_retirement(
                    api.request(
                        reqwest::Method::DELETE,
                        &format!("/v1/workflows/{id}"),
                        &key,
                    )
                    .query(&[("base_revision", base_revision)]),
                    id,
                )?;
                return Ok(());
            }
            Self::Create { ref file } | Self::Edit { ref file, .. } => {
                let (method, path) = match self {
                    Self::Create { .. } => (reqwest::Method::POST, "/v1/workflows".into()),
                    Self::Edit { id, .. } => (reqwest::Method::PUT, format!("/v1/workflows/{id}")),
                    Self::Show { .. } | Self::Retire { .. } => unreachable!(),
                };
                let limit = MAX_WORKFLOW_EDIT_BYTES * 4;
                let mut bytes = Vec::new();
                std::fs::File::open(file)?
                    .take(limit as u64 + 1)
                    .read_to_end(&mut bytes)?;
                anyhow::ensure!(
                    bytes.len() <= limit,
                    "workflow definition file exceeds {limit} bytes"
                );
                let definition: WorkflowDefinition = serde_json::from_slice(&bytes)?;
                let bytes = serde_json::to_vec(&definition)?;
                anyhow::ensure!(
                    bytes.len() <= MAX_WORKFLOW_EDIT_BYTES,
                    "compact workflow definition exceeds {MAX_WORKFLOW_EDIT_BYTES} bytes"
                );
                api.request(method, &path, &key)
                    .header("Content-Type", "application/json")
                    .body(bytes)
            }
        };
        let bytes = client::request_bounded(request, MAX_WORKFLOW_EDIT_BYTES as u64)?;
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(&bytes)?;
        stdout.write_all(b"\n")?;
        Ok(())
    }
}

#[derive(Subcommand)]
enum RunCommand {
    Inspect {
        id: Uuid,
        #[arg(long)]
        claim_id: Uuid,
        #[arg(long)]
        execution_id: Uuid,
    },
    Take {
        id: Uuid,
        #[arg(long)]
        claim_id: Uuid,
        action: String,
        #[arg(long)]
        execution_id: Uuid,
        #[arg(long)]
        base_version: i64,
        #[arg(long)]
        workflow_revision: u32,
        #[arg(long = "evidence-version")]
        evidence_versions: Vec<Uuid>,
    },
    Propose {
        id: Uuid,
        #[arg(long)]
        claim_id: Uuid,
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
}

#[derive(Subcommand)]
enum Issue {
    /// List or search issues as the direct owner.
    List(issue_list::Options),
    /// Append a comment as the direct owner or an admitted agent.
    Comment {
        id: IssueReference,
        #[command(flatten)]
        comment: issue_comments::AppendComment,
    },
    /// Read one page of comments as the direct owner.
    Comments {
        id: IssueReference,
        #[command(flatten)]
        page: issue_comments::ListComments,
    },
    /// Replace the task at an observed version as the direct owner.
    Edit {
        id: IssueReference,
        #[command(flatten)]
        edit: issue_edit::EditIssue,
    },
    /// Inspect configured backlog actions with the direct owner key.
    Workflow {
        /// Issue UUID, project/number, or number in the configured project.
        id: IssueReference,
    },
    /// Take a configured backlog-to-active action as the direct owner.
    Activate {
        /// Issue UUID, project/number, or number in the configured project.
        id: IssueReference,
        /// Exact action slug from issue workflow (lowercase ASCII letters, digits, _ or -).
        action: String,
        #[arg(long)]
        base_version: i64,
        #[arg(long)]
        workflow_revision: u32,
        /// Current artifact version for one gate. Repeat in definition order.
        #[arg(long = "evidence-version")]
        evidence_versions: Vec<Uuid>,
    },
    /// Move an issue to another active state of its workflow as the direct owner.
    Move {
        id: IssueReference,
        #[arg(long)]
        state: Uuid,
        #[arg(long)]
        base_version: i64,
        #[arg(long)]
        workflow_revision: u32,
    },
    /// Resume one parked issue at an observed version as the direct owner.
    Resume {
        id: IssueReference,
        #[arg(long)]
        base_version: i64,
    },
    /// Revoke one exact issue claim as the direct owner.
    Revoke {
        id: IssueReference,
        #[arg(long)]
        claim: Uuid,
    },
    /// Release this execution's claim on an issue with an effective blocker.
    Handoff {
        #[arg(value_name = "ISSUE_UUID")]
        issue: Uuid,
        #[arg(long)]
        base_version: i64,
    },
    Approve {
        id: IssueReference,
        #[arg(long)]
        base_version: i64,
    },
    Reject {
        id: IssueReference,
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
        blocked_by: Vec<IssueReference>,
        /// Existing issue that depends on this new issue, repeatable.
        #[arg(long)]
        blocks: Vec<IssueReference>,
        /// Direct duplicate target of the new issue.
        #[arg(long)]
        duplicate_of: Option<IssueReference>,
        /// Reuse this ID when retrying the same create across CLI invocations.
        #[arg(long, default_value_t = Uuid::new_v4())]
        request_id: Uuid,
    },
    /// Make the first issue block the second.
    Block(BlockerArgs),
    /// Remove the first issue as a blocker of the second.
    Unblock(BlockerArgs),
    /// Set, move, or remove a declared duplicate relation with the direct user key.
    Duplicate {
        #[command(subcommand)]
        command: Duplicate,
    },
    /// Inspect run-level usage for an agent that claimed this issue.
    Usage {
        id: IssueReference,
        #[arg(long)]
        run: Uuid,
    },
    /// Show an issue or read an agent run that claimed it.
    Show {
        /// Issue UUID, project/number, or number in the configured project.
        id: IssueReference,
        /// Inspect the agent run, including its ordered log chunks.
        #[arg(long)]
        run: Option<Uuid>,
    },
}

#[derive(clap::Args)]
struct BlockerArgs {
    /// Prerequisite issue reference (UUID, project/number, or number).
    blocker: IssueReference,
    /// Dependent issue reference (UUID, project/number, or number).
    blocked: IssueReference,
    /// Use the key for this admitted run. Both issue arguments must be UUIDs.
    #[arg(long, requires_all = ["execution_id", "claim_id"])]
    run_id: Option<Uuid>,
    /// The ID presented at start admission.
    #[arg(long, requires = "run_id")]
    execution_id: Option<Uuid>,
    /// The live claim for one of the two issues.
    #[arg(long, requires = "run_id")]
    claim_id: Option<Uuid>,
}

#[derive(Subcommand)]
enum Duplicate {
    Add {
        issue: IssueReference,
        target: IssueReference,
    },
    Move {
        issue: IssueReference,
        from: IssueReference,
        to: IssueReference,
    },
    Remove {
        issue: IssueReference,
        target: IssueReference,
    },
}

fn secret(name: &str) -> Result<String> {
    std::env::var(name).with_context(|| format!("configure {name} in the environment"))
}

const AGENT_ISSUE_ENV: [&str; 3] = ["SHUNT_AGENT_RUN", "SHUNT_AGENT_EXECUTION", "SHUNT_RUN_KEY"];

fn agent_issue_selected() -> bool {
    AGENT_ISSUE_ENV
        .iter()
        .any(|name| std::env::var_os(name).is_some())
}

fn agent_issue_credentials() -> Result<(Uuid, Uuid, String)> {
    let read = |name| {
        std::env::var(name)
            .map_err(|_| anyhow::anyhow!("configure {name} as UTF-8 in the environment"))
    };
    let parse_id =
        |name| Uuid::parse_str(&read(name)?).map_err(|_| anyhow::anyhow!("{name} must be a UUID"));
    let [run, execution, key] = AGENT_ISSUE_ENV;
    let run = parse_id(run)?;
    let execution = parse_id(execution)?;
    let key = read(key)?;
    anyhow::ensure!(!key.trim().is_empty(), "SHUNT_RUN_KEY must be nonblank");
    Ok((run, execution, key))
}

fn agent_issue_request(
    api: &client::Api,
    id: IssueReference,
    method: reqwest::Method,
    suffix: &str,
) -> Result<reqwest::blocking::RequestBuilder> {
    let IssueReference::Id(id) = id else {
        anyhow::bail!("agent issue commands require an issue UUID");
    };
    let (run, execution, key) = agent_issue_credentials()?;
    Ok(api
        .request(method, &format!("/v1/issues/{id}{suffix}"), &key)
        .query(&[("run_id", run), ("execution_id", execution)]))
}

fn path() -> OsString {
    std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into())
}

fn main() -> Result<()> {
    let mut matches = Cli::command().get_matches();
    let server_source = matches.value_source("server");
    let cli = Cli::from_arg_matches_mut(&mut matches).unwrap_or_else(|error| error.exit());
    anyhow::ensure!(
        cli.project.is_none()
            || matches!(
                &cli.command,
                Command::Context { .. }
                    | Command::Usage { .. }
                    | Command::Issue {
                        command: Issue::List(_) | Issue::Create { .. }
                    }
                    | Command::Project {
                        command: project_pause::Command::Show
                            | project_pause::Command::Pause { .. }
                            | project_pause::Command::Resume { .. }
                            | project_pause::Command::Archive { .. }
                            | project_pause::Command::Unarchive { .. }
                            | project_pause::Command::SetDefaultWorkflow { .. }
                            | project_pause::Command::AgentPairs { .. }
                            | project_pause::Command::SetAgentPairs { .. }
                    }
            ),
        "--project is supported only by context, usage export, issue list/create, and project show/pause/resume/archive/unarchive/set-default-workflow/agent-pairs/set-agent-pairs"
    );
    match cli.command {
        Command::Config(options) => options.run(&cli.server, server_source),
        Command::Context { command } => command.run(&cli.server, cli.project.as_deref()),
        Command::Journal { command } => command.run(&cli.server),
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
        Command::Agent { command } => command.run(&cli.server),
        Command::Usage { command } => command.run(&cli.server, cli.project.as_deref()),
        Command::Project { command } => command.run(&cli.server, cli.project.as_deref()),
        Command::Runner(config) => client::runner(&cli.server, config),
        Command::Execute(config) => executor::execute(&cli.server, config),
        Command::Workflow {
            command: Workflow::Definition { command },
        } => command.run(&cli.server),
        Command::Workflow { command } => {
            let api = client::Api::new(&cli.server)?;
            let key = secret("SHUNT_EXTERNAL_KEY")?;
            let bytes = match command {
                Workflow::Watch(watch) => return watch.run(&api, &key),
                Workflow::Definition { .. } => unreachable!(),
                Workflow::Inspect { id } => {
                    client::request(api.get(&format!("/v1/issues/{id}/workflow"), &key))?
                }
                Workflow::Take {
                    id,
                    action,
                    base_version,
                    workflow_revision,
                    route_decision,
                    evidence_versions,
                } => {
                    anyhow::ensure!(
                        shunt::workflow::valid_id(&action),
                        "invalid workflow action ID"
                    );
                    client::request_action(api.post(
                        &format!("/v1/issues/{id}/workflow/{action}"),
                        &key,
                        &ExternalAction {
                            base_version,
                            workflow_revision,
                            route_decision,
                            evidence_versions,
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
                RunCommand::Inspect {
                    id,
                    claim_id,
                    execution_id,
                } => api
                    .get(&format!("/v1/agents/{id}/claims/{claim_id}/workflow"), &key)
                    .query(&[("execution_id", execution_id)]),
                RunCommand::Take {
                    id,
                    claim_id,
                    action,
                    execution_id,
                    base_version,
                    workflow_revision,
                    evidence_versions,
                } => {
                    anyhow::ensure!(
                        shunt::workflow::valid_id(&action),
                        "invalid workflow action ID"
                    );
                    api.post(
                        &format!("/v1/agents/{id}/claims/{claim_id}/action"),
                        &key,
                        &store::agent_work::Act {
                            execution_id,
                            action,
                            body: TakeClaimAction {
                                base_version,
                                workflow_revision,
                                evidence_versions,
                            },
                        },
                    )
                }
                RunCommand::Propose {
                    id,
                    claim_id,
                    execution_id,
                    task,
                    requested_state,
                    blocks_parent,
                    request_id,
                } => api.post(
                    &format!("/v1/agents/{id}/claims/{claim_id}/proposals"),
                    &key,
                    &ProposeChild {
                        task,
                        execution_id,
                        request_id,
                        requested_state: requested_state.map(Into::into),
                        blocks_parent,
                    },
                ),
            };
            print_json(&client::request_action(request)?)
        }
        Command::Issue {
            command:
                Issue::Handoff {
                    issue,
                    base_version,
                },
        } => {
            let api = client::Api::new(&cli.server)?;
            let (run, execution_id, key) = agent_issue_credentials()?;
            print_json(&client::request_action(api.post(
                &format!("/v1/agents/{run}/issues/{issue}/handoff"),
                &key,
                &ConfirmHandoff {
                    execution_id,
                    base_version,
                },
            ))?)
        }
        Command::Issue { command } => {
            let api = client::Api::new(&cli.server)?;
            let command = match command {
                Issue::Show { id, run } if agent_issue_selected() => {
                    anyhow::ensure!(run.is_none(), "agent issue show does not support --run");
                    let request = agent_issue_request(&api, id, reqwest::Method::GET, "")?;
                    return print_json(&client::request(request)?);
                }
                Issue::Comment { id, comment } if agent_issue_selected() => {
                    let request =
                        agent_issue_request(&api, id, reqwest::Method::POST, "/comments")?;
                    let comment = comment.resolve_cli_body()?;
                    let bytes = client::request(request.json(&comment))
                        .context("comment failed. Inspect with `shunt issue show` using the same issue UUID and agent environment")?;
                    return print_json(&bytes);
                }
                command => command,
            };
            let key = secret(match &command {
                Issue::Block(args) | Issue::Unblock(args) if args.run_id.is_some() => {
                    "SHUNT_RUN_KEY"
                }
                _ => "SHUNT_USER_KEY",
            })?;
            let project = ConfiguredProject {
                api: &api,
                owner_key: &key,
            };
            let bytes = match command {
                Issue::List(options) => return options.run(&project, cli.project.as_deref()),
                Issue::Comment { id, comment } => {
                    let comment = comment.resolve_cli_body()?;
                    let id = project.resolve(&id)?;
                    client::request(api.post(&format!("/v1/issues/{id}/comments"), &key, &comment))
                        .with_context(|| {
                            format!("comment failed. Inspect with `shunt issue show {id}`")
                        })?
                }
                Issue::Comments { id, page } => {
                    let id = project.resolve(&id)?;
                    client::request(
                        api.get(&format!("/v1/issues/{id}/comments"), &key)
                            .query(&page),
                    )?
                }
                Issue::Edit { id, edit } => {
                    let path = project.owner_issue_path(&id)?;
                    client::request(api.request(reqwest::Method::PATCH, &path, &key).json(&edit))
                        .with_context(|| match path.strip_prefix("/v1/issues/") {
                        Some(id) => format!("edit failed. Inspect with `shunt issue show {id}`"),
                        None => {
                            "edit failed. Inspect the same project-qualified issue before retrying"
                                .into()
                        }
                    })?;
                    return Ok(());
                }
                Issue::Workflow { id } => {
                    let path = project.owner_issue_path(&id)?;
                    client::request(api.get(&format!("{path}/activation"), &key))?
                }
                Issue::Activate {
                    id,
                    action,
                    base_version,
                    workflow_revision,
                    evidence_versions,
                } => {
                    anyhow::ensure!(
                        shunt::workflow::valid_id(&action),
                        "invalid workflow action ID"
                    );
                    let path = project.owner_issue_path(&id)?;
                    client::request_action(api.post(
                        &format!("{path}/activation/{action}"),
                        &key,
                        &LifecycleAction {
                            base_version,
                            workflow_revision,
                            evidence_versions,
                        },
                    ))
                    .context(
                        "activation failed; inspect the same issue with shunt issue workflow",
                    )?
                }
                Issue::Move {
                    id,
                    state,
                    base_version,
                    workflow_revision,
                } => {
                    let id = project.resolve(&id)?;
                    client::request(api.post(
                        &format!("/v1/issues/{id}/move"),
                        &key,
                        &DirectMove {
                            state,
                            base_version,
                            workflow_revision,
                        },
                    ))
                    .with_context(|| {
                        format!("move failed. Inspect with `shunt issue show {id}`")
                    })?;
                    return Ok(());
                }
                Issue::Resume { id, base_version } => {
                    let id = project.resolve(&id)?;
                    client::request(api.post(
                        &format!("/v1/issues/{id}/resume"),
                        &key,
                        &serde_json::json!({"base_version": base_version}),
                    ))?;
                    return Ok(());
                }
                Issue::Handoff { .. } => unreachable!(),
                Issue::Revoke { id, claim } => {
                    let id = project.resolve(&id)?;
                    client::request(api.post(
                        &format!("/v1/issues/{id}/claims/{claim}/revoke"),
                        &key,
                        &(),
                    ))?;
                    return Ok(());
                }
                Issue::Approve {
                    ref id,
                    base_version,
                }
                | Issue::Reject {
                    ref id,
                    base_version,
                } => {
                    let path = project.owner_issue_path(id)?;
                    let decision = if matches!(command, Issue::Approve { .. }) {
                        ReviewDecision::Approve
                    } else {
                        ReviewDecision::Reject
                    };
                    client::request(api.post(
                        &format!("{path}/review"),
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
                    let path = project.owner_collection_path(cli.project.as_deref())?;
                    let body = CreateIssue {
                        task,
                        workflow_revision,
                        duplicate_of: duplicate_of
                            .map(|issue| {
                                project.resolve_create_relation("--duplicate-of", &issue, &path)
                            })
                            .transpose()?,
                        request_id,
                        blocked_by: blocked_by
                            .into_iter()
                            .map(|issue| {
                                project.resolve_create_relation("--blocked-by", &issue, &path)
                            })
                            .collect::<Result<_>>()?,
                        blocks: blocks
                            .into_iter()
                            .map(|issue| project.resolve_create_relation("--blocks", &issue, &path))
                            .collect::<Result<_>>()?,
                    };
                    client::request(api.post(&path, &key, &body))?
                }
                Issue::Block(ref args) | Issue::Unblock(ref args) => {
                    let method = if matches!(command, Issue::Block(_)) {
                        reqwest::Method::PUT
                    } else {
                        reqwest::Method::DELETE
                    };
                    let (prerequisite, dependent) = if args.run_id.is_some() {
                        (args.blocker.run_scoped_id()?, args.blocked.run_scoped_id()?)
                    } else {
                        (
                            project.resolve_blocker_relation("blocker", &args.blocker)?,
                            project.resolve_blocker_relation("blocked", &args.blocked)?,
                        )
                    };
                    let request = api.request(
                        method,
                        &format!("/v1/issues/{dependent}/blockers/{prerequisite}"),
                        &key,
                    );
                    let request = match (args.run_id, args.execution_id, args.claim_id) {
                        (Some(run), Some(execution), Some(claim)) => request.query(&[
                            ("run_id", run),
                            ("execution_id", execution),
                            ("claim_id", claim),
                        ]),
                        (None, None, None) => request,
                        _ => anyhow::bail!(
                            "provide --run-id, --execution-id, and --claim-id together"
                        ),
                    };
                    client::request(request)?;
                    return Ok(());
                }
                Issue::Duplicate { command } => {
                    let (issue, edit) = match command {
                        Duplicate::Add { issue, target } => (
                            project.resolve_relation("alias", &issue)?,
                            ChangeDuplicate::Add {
                                target: project.resolve_relation("target", &target)?,
                            },
                        ),
                        Duplicate::Move { issue, from, to } => (
                            project.resolve_relation("alias", &issue)?,
                            ChangeDuplicate::Move {
                                from: project.resolve_relation("from", &from)?,
                                to: project.resolve_relation("to", &to)?,
                            },
                        ),
                        Duplicate::Remove { issue, target } => (
                            project.resolve_relation("alias", &issue)?,
                            ChangeDuplicate::Remove {
                                target: project.resolve_relation("target", &target)?,
                            },
                        ),
                    };
                    client::request(api.post(
                        &format!("/v1/issues/{issue}/duplicate"),
                        &key,
                        &edit,
                    ))?;
                    return Ok(());
                }
                Issue::Usage { id, run } => {
                    let id = project.resolve(&id)?;
                    client::request(api.get(&format!("/v1/issues/{id}/runs/{run}/usage"), &key))?
                }
                Issue::Show { id, run } => {
                    let path = match run {
                        Some(run) => format!("/v1/issues/{}/runs/{run}", project.resolve(&id)?),
                        None => project.owner_issue_path(&id)?,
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
