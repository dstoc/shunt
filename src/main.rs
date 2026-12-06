mod agent_cli;
mod api_key;
mod artifacts;
mod auth;
mod backup;
mod cli_config;
mod cli_help;
mod client;
mod executor;
mod integration_grant;
mod integration_key;
mod issue_comments;
mod issue_edit;
mod issue_list;
mod issue_reference;
mod owner_context;
mod owner_journal;
mod project_pause;
mod recovery;
mod restore;
mod runner_pickup;
mod server;
mod store;
mod supervisor;
mod workflow_watch;

use std::ffi::OsString;

use anyhow::{Context, Result};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use issue_reference::{ConfiguredProject, IssueReference};
use shunt::protocol::{
    ChangeDuplicate, ConfirmHandoff, CreateIssue, DirectMove, LifecycleAction, ProposeChild,
    Review, ReviewDecision, TakeClaimAction,
};
use uuid::Uuid;

mod usage_export;

#[derive(Parser)]
#[command(
    version,
    about = "Self-hosted work orchestration",
    after_help = "SHUNT_SERVER sets the API origin for client commands, including runner and execute.\nDefault: http://127.0.0.1:3000. Use config to inspect it offline.\nSHUNT_PROJECT sets the default for owner project commands and supported issue numbers.\nUse serve --listen to set the bind address. Backups work offline."
)]
struct Cli {
    /// Select a project by exact name or ID for context, usage export, and supported issue and project commands. Overrides SHUNT_PROJECT.
    #[arg(long)]
    project: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Start the Shunt HTTP server.
    Serve(server::Options),
    /// Manage agent runs.
    ///
    /// Use an owner key.
    Agent {
        #[command(subcommand)]
        command: agent_cli::Command,
    },
    /// Show the effective API origin and the client key setting.
    Config(cli_config::Options),
    /// Manage scoped launch context.
    #[command(
        after_help = "Set SHUNT_API_KEY to the owner key. To select a project by exact name or ID, put --project before context.\n\n  shunt --project 'Ops / West' context list"
    )]
    Context {
        #[command(subcommand)]
        command: owner_context::Command,
    },
    /// Manage the live state journal.
    ///
    /// Set SHUNT_API_KEY to the owner key.
    Journal {
        #[command(subcommand)]
        command: owner_journal::Command,
    },
    /// Inspect or release the restored copy's dispatch hold.
    Restore {
        #[command(subcommand)]
        command: Restore,
    },
    /// Publish and retrieve issue evidence.
    ///
    /// Set SHUNT_API_KEY to the owner key.
    Artifact {
        #[command(subcommand)]
        command: artifacts::Command,
    },
    /// Maintain an offline single-database backup.
    Backup {
        #[command(subcommand)]
        command: backup::Command,
    },
    /// Export settled run usage for a project and time window.
    Usage {
        #[command(subcommand)]
        command: usage_export::Command,
    },
    /// Manage access for the configured integration.
    Integration {
        #[command(subcommand)]
        command: integration_grant::Command,
    },
    /// Manage projects and control pickup in the configured project.
    Project {
        #[command(subcommand)]
        command: project_pause::Command,
    },
    /// Run a local runner or control its pickup.
    Runner(client::RunnerConfig),
    /// Receive one assignment on stdin and execute it.
    Execute(executor::CommandConfig),
    /// Follow workflow activity or manage workflow definitions.
    ///
    /// Use an integration key for watch and an owner key for definition commands.
    Workflow {
        #[command(subcommand)]
        command: Workflow,
    },
    /// Create, inspect, and manage issues.
    ///
    /// Set SHUNT_API_KEY for the role you are using. Integration keys use issue transition. Agent create, list, show, comments, comment, handoff, queue, claim, actions, and transition also use SHUNT_AGENT_RUN and SHUNT_AGENT_EXECUTION. Block and unblock can use a run key with explicit scope flags.
    Issue {
        #[command(subcommand)]
        command: Issue,
    },
}

#[derive(Subcommand)]
enum Restore {
    /// Show the dispatch hold on this restored copy.
    Status,
    /// Release the restored copy’s dispatch hold.
    Activate {
        /// Current restore UUID from restore status.
        restore_id: Uuid,
        /// Confirm that the original deployment is fenced.
        #[arg(long, required = true)]
        original_fenced: bool,
    },
}

#[derive(Subcommand)]
enum Workflow {
    /// Read or edit a workflow definition.
    ///
    /// Set SHUNT_API_KEY to the owner key.
    Definition {
        #[command(subcommand)]
        command: WorkflowDefinitionCommand,
    },
    /// Follow one issue as newline-delimited JSON.
    Watch(workflow_watch::Watch),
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
        let key = crate::api_key::read()?;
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
enum Issue {
    /// List eligible issues for this execution.
    #[command(hide = true)]
    Queue,
    /// Claim a candidate observed with issue queue.
    #[command(hide = true)]
    Claim {
        #[arg(long)]
        candidate: String,
        /// Reuse this ID when retrying the same candidate.
        #[arg(long, default_value_t=Uuid::new_v4())]
        request_id: Uuid,
    },
    #[command(about = "Show available workflow actions.")]
    Actions {
        /// Issue UUID, or a project-qualified or bare number with an owner key.
        issue: IssueReference,
    },
    /// Take a workflow action as an admitted agent or an integration.
    ///
    /// Read the current versions with issue actions.
    #[command(hide = true)]
    Transition {
        /// Issue UUID.
        issue: Uuid,
        /// Exact action ID from the workflow observation.
        action: String,
        #[arg(long)]
        base_version: i64,
        #[arg(long)]
        workflow_revision: u32,
        /// Current artifact version for one gate. Repeat in definition order.
        #[arg(long = "evidence-version")]
        evidence_versions: Vec<Uuid>,
    },
    /// List or search issues.
    List(issue_list::Options),
    /// Append a comment to an issue.
    Comment {
        id: IssueReference,
        #[command(flatten)]
        comment: issue_comments::AppendComment,
    },
    /// Read one page of issue comments.
    Comments {
        id: IssueReference,
        #[command(flatten)]
        page: issue_comments::ListComments,
    },
    /// Replace an issue’s task.
    Edit {
        id: IssueReference,
        #[command(flatten)]
        edit: issue_edit::EditIssue,
    },
    /// Activate a backlog issue.
    ///
    /// Use the direct owner key and the observations from issue actions.
    Activate {
        /// Issue UUID, project/number, or number in the selected project.
        id: IssueReference,
        /// Exact action slug from issue actions (lowercase ASCII letters, digits, _ or -).
        action: String,
        #[arg(long)]
        base_version: i64,
        #[arg(long)]
        workflow_revision: u32,
        /// Current artifact version for one gate. Repeat in definition order.
        #[arg(long = "evidence-version")]
        evidence_versions: Vec<Uuid>,
    },
    /// Move an issue to another active state in its workflow.
    Move {
        /// Issue UUID, project/number, or number in the selected project.
        id: IssueReference,
        #[arg(long)]
        state: Uuid,
        #[arg(long)]
        base_version: i64,
        #[arg(long)]
        workflow_revision: u32,
    },
    /// Park an issue to stop dispatch.
    Park {
        id: IssueReference,
        #[arg(long)]
        base_version: i64,
    },
    /// Resume a parked issue.
    Resume {
        id: IssueReference,
        #[arg(long)]
        base_version: i64,
    },
    /// Revoke an issue claim.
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
    /// Approve a quarantined issue at its observed version.
    Approve {
        id: IssueReference,
        #[arg(long)]
        base_version: i64,
    },
    /// Reject a quarantined issue at its observed version.
    Reject {
        id: IssueReference,
        #[arg(long)]
        base_version: i64,
    },
    /// Create an issue in the selected project.
    Create {
        #[arg(long)]
        task: String,
        /// Parent issue UUID for an agent proposal.
        #[arg(long)]
        parent: Option<Uuid>,
        /// Parent issue version from issue show or issue actions.
        #[arg(long)]
        base_version: Option<i64>,
        /// Requested workflow state ID. Defaults to the workflow's initial state.
        #[arg(long)]
        requested_state: Option<String>,
        /// Make the proposed child block its parent.
        #[arg(long)]
        blocks_parent: bool,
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
    /// Manage declared duplicate relations.
    ///
    /// With a run key, use issue UUIDs from the run's project. Add and remove
    /// require a live claim on either endpoint. Move requires a claim on the
    /// alias or on both targets.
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
    #[command(about = "Show an issue.")]
    Show {
        /// Issue UUID, project/number, or number in the selected project.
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
    /// Declare an issue as a duplicate of another issue.
    Add {
        issue: IssueReference,
        target: IssueReference,
    },
    /// Change the declared duplicate target.
    Move {
        issue: IssueReference,
        from: IssueReference,
        to: IssueReference,
    },
    /// Remove the declared duplicate relation to the given target.
    Remove {
        issue: IssueReference,
        target: IssueReference,
    },
}

fn secret(name: &str) -> Result<String> {
    std::env::var(name).with_context(|| format!("configure {name} in the environment"))
}

const AGENT_RUN: &str = "SHUNT_AGENT_RUN";
const AGENT_EXECUTION: &str = "SHUNT_AGENT_EXECUTION";

fn agent_issue_selected() -> bool {
    api_key::Kind::from_env() == Some(api_key::Kind::Run)
        || [AGENT_RUN, AGENT_EXECUTION]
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
    let run = parse_id(AGENT_RUN)?;
    let execution = parse_id(AGENT_EXECUTION)?;
    let key = api_key::read()?;
    Ok((run, execution, key))
}

fn require_agent_work_credentials() -> Result<(Uuid, Uuid, String)> {
    let (run, execution, key) = agent_issue_credentials()?;
    anyhow::ensure!(
        api_key::Kind::of(&key) == Some(api_key::Kind::Run),
        "this command requires a run key in SHUNT_API_KEY"
    );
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
    let mut matches = cli_help::matches(Cli::command());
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
    let configured_server = std::env::var_os(client::SERVER_ENV);
    let server = || {
        configured_server
            .as_deref()
            .map_or(Ok(client::DEFAULT_ORIGIN), |value| {
                value.to_str().context(
                    "invalid API origin from SHUNT_SERVER. Expected a loopback HTTP origin.",
                )
            })
    };
    let server_source = if configured_server.is_some() {
        client::SERVER_ENV
    } else {
        "default"
    };
    match cli.command {
        Command::Config(options) => options.run(server()?, server_source),
        Command::Context { command } => command.run(server()?, cli.project.as_deref()),
        Command::Journal { command } => command.run(server()?),
        Command::Artifact { command } => command.run(server()?),
        Command::Backup { command } => command.run(),
        Command::Serve(options) => tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?
            .block_on(server::serve(options)),
        Command::Restore { command } => {
            let api = client::Api::new(server()?)?;
            let key = crate::api_key::read()?;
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
        Command::Agent { command } => command.run(server()?),
        Command::Usage { command } => command.run(server()?, cli.project.as_deref()),
        Command::Integration { command } => command.run(server()?),
        Command::Project { command } => command.run(server()?, cli.project.as_deref()),
        Command::Runner(config) => config.run(server()?),
        Command::Execute(config) => executor::execute(server()?, config),
        Command::Workflow {
            command: Workflow::Definition { command },
        } => command.run(server()?),
        Command::Workflow {
            command: Workflow::Watch(watch),
        } => {
            let api = client::Api::new(server()?)?;
            let key = crate::api_key::read()?;
            watch.run(&api, &key)
        }
        Command::Issue {
            command:
                Issue::Handoff {
                    issue,
                    base_version,
                },
        } => {
            let api = client::Api::new(server()?)?;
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
            let api = client::Api::new(server()?)?;
            let command = match command {
                Issue::Queue => {
                    let (run, execution_id, key) = require_agent_work_credentials()?;
                    return print_json(&client::request_action(
                        api.get(&format!("/v1/agents/{run}/queue"), &key)
                            .query(&[("execution_id", execution_id)]),
                    )?);
                }
                Issue::Claim {
                    candidate,
                    request_id,
                } => {
                    let (run, execution_id, key) = require_agent_work_credentials()?;
                    return print_json(&client::request_action(api.post(
                        &format!("/v1/agents/{run}/claims"),
                        &key,
                        &store::agent_work::Claim {
                            execution_id,
                            request: request_id,
                            candidate: serde_json::from_str(&candidate)?,
                        },
                    ))?);
                }
                Issue::Actions { issue } => {
                    if agent_issue_selected() {
                        let IssueReference::Id(issue) = issue else {
                            anyhow::bail!("agent action inspection requires an issue UUID");
                        };
                        let (run, execution_id, key) = require_agent_work_credentials()?;
                        return print_json(&client::request_action(
                            api.get(&format!("/v1/agents/{run}/issues/{issue}/workflow"), &key)
                                .query(&[("execution_id", execution_id)]),
                        )?);
                    }
                    let key = api_key::read()?;
                    let path = if api_key::Kind::of(&key) == Some(api_key::Kind::Owner) {
                        ConfiguredProject {
                            api: &api,
                            owner_key: &key,
                        }
                        .owner_issue_path(&issue)?
                    } else {
                        let IssueReference::Id(issue) = issue else {
                            anyhow::bail!("only owner keys can inspect actions by issue number");
                        };
                        format!("/v1/issues/{issue}")
                    };
                    return print_json(&client::request(
                        api.get(&format!("{path}/workflow"), &key),
                    )?);
                }
                Issue::Transition {
                    issue,
                    action,
                    base_version,
                    workflow_revision,
                    evidence_versions,
                } => {
                    let body = TakeClaimAction {
                        base_version,
                        workflow_revision,
                        evidence_versions,
                    };
                    if api_key::Kind::from_env() == Some(api_key::Kind::Integration) {
                        anyhow::ensure!(
                            !agent_issue_selected(),
                            "integration transition requires an environment without agent execution context"
                        );
                        anyhow::ensure!(
                            shunt::workflow::valid_id(&action),
                            "invalid workflow action ID"
                        );
                        let key = api_key::read()?;
                        let result = client::request_action(api.post(
                            &format!("/v1/integration/issues/{issue}/transition/{action}"),
                            &key,
                            &body,
                        ))
                        .context("transition failed; inspect the workflow again")?;
                        return print_json(&result);
                    }
                    let (run, execution_id, key) = require_agent_work_credentials()?;
                    return print_json(&client::request_action(api.post(
                        &format!("/v1/agents/{run}/issues/{issue}/action"),
                        &key,
                        &store::agent_work::Act {
                            execution_id,
                            action,
                            body,
                        },
                    ))?);
                }
                Issue::List(options) if agent_issue_selected() => {
                    anyhow::ensure!(
                        cli.project.is_none(),
                        "agent issue list does not support --project"
                    );
                    let (run, execution, key) = require_agent_work_credentials()?;
                    return options.run_for_agent(
                        api.get("/v1/issues", &key)
                            .query(&[("run_id", run), ("execution_id", execution)]),
                    );
                }
                Issue::Comments { id, page } if agent_issue_selected() => {
                    let IssueReference::Id(id) = id else {
                        anyhow::bail!("agent issue comments require an issue UUID");
                    };
                    let (run, execution, key) = require_agent_work_credentials()?;
                    return print_json(&client::request(
                        api.get(&format!("/v1/issues/{id}/comments"), &key)
                            .query(&[("run_id", run), ("execution_id", execution)])
                            .query(&page),
                    )?);
                }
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
            let key = api_key::read()?;
            let project = ConfiguredProject {
                api: &api,
                owner_key: &key,
            };
            let bytes = match command {
                Issue::List(options) => return options.run(&project, cli.project.as_deref()),
                Issue::Comment { id, comment } => {
                    let comment = comment.resolve_cli_body()?;
                    let path = project.owner_issue_path(&id)?;
                    client::request(api.post(&format!("{path}/comments"), &key, &comment))
                        .with_context(|| match path.strip_prefix("/v1/issues/") {
                            Some(id) => {
                                format!("comment failed. Inspect with `shunt issue show {id}`")
                            }
                            None => {
                                format!("comment failed. Fetch the current issue with GET {path}")
                            }
                        })?
                }
                Issue::Comments { id, page } => {
                    let path = project.owner_issue_path(&id)?;
                    client::request(api.get(&format!("{path}/comments"), &key).query(&page))?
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
                    .context("activation failed; inspect the same issue with shunt issue actions")?
                }
                Issue::Move {
                    id,
                    state,
                    base_version,
                    workflow_revision,
                } => {
                    let path = project.owner_issue_path(&id)?;
                    client::request(api.post(
                        &format!("{path}/move"),
                        &key,
                        &DirectMove {
                            state,
                            base_version,
                            workflow_revision,
                        },
                    ))
                    .with_context(|| {
                        match path.strip_prefix("/v1/issues/") {
                            Some(id) => {
                                format!("move failed. Inspect with `shunt issue show {id}`")
                            }
                            None => format!("move failed. Fetch the current issue with GET {path}"),
                        }
                    })?;
                    return Ok(());
                }
                Issue::Park { id, base_version } => {
                    let path = project.owner_issue_path(&id)?;
                    client::request(api.post(
                        &format!("{path}/park"),
                        &key,
                        &serde_json::json!({"base_version":base_version}),
                    ))
                    .with_context(|| {
                        format!("park failed. Fetch the current issue with GET {path}")
                    })?;
                    return Ok(());
                }
                Issue::Resume { id, base_version } => {
                    let path = project.owner_issue_path(&id)?;
                    let result = client::request(api.post(
                        &format!("{path}/resume"),
                        &key,
                        &serde_json::json!({"base_version": base_version}),
                    ));
                    if path.starts_with("/v1/projects/") {
                        result.with_context(|| {
                            format!("resume failed. Fetch the current issue with GET {path}")
                        })?;
                    } else {
                        result?;
                    }
                    return Ok(());
                }
                Issue::Handoff { .. }
                | Issue::Queue
                | Issue::Claim { .. }
                | Issue::Actions { .. }
                | Issue::Transition { .. } => unreachable!(),
                Issue::Revoke { id, claim } => {
                    let path = project.owner_issue_path(&id)?;
                    client::request(api.post(&format!("{path}/claims/{claim}/revoke"), &key, &()))?;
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
                    parent,
                    base_version,
                    requested_state,
                    blocks_parent,
                } => {
                    if agent_issue_selected() {
                        let (run, execution_id, key) = require_agent_work_credentials()?;
                        anyhow::ensure!(
                            cli.project.is_none()
                                && workflow_revision.is_none()
                                && blocked_by.is_empty()
                                && blocks.is_empty()
                                && duplicate_of.is_none(),
                            "agent issue create does not accept owner project, workflow revision, or relation options"
                        );
                        let (Some(parent), Some(parent_base_version)) = (parent, base_version)
                        else {
                            anyhow::bail!(
                                "agent issue create requires --parent and --base-version"
                            );
                        };
                        anyhow::ensure!(
                            parent_base_version > 0,
                            "expected a positive parent issue version"
                        );
                        let bytes = client::request_action(api.post(
                            &format!("/v1/agents/{run}/issues/{parent}/proposals"),
                            &key,
                            &ProposeChild {
                                execution_id,
                                request_id,
                                parent_base_version,
                                task,
                                requested_state: requested_state.map(Into::into),
                                blocks_parent,
                            },
                        ))?;
                        print_json(&bytes)?;
                        eprintln!("Submitted for approval.");
                        return Ok(());
                    }
                    anyhow::ensure!(
                        parent.is_none()
                            && base_version.is_none()
                            && requested_state.is_none()
                            && !blocks_parent,
                        "agent proposal options require an admitted run"
                    );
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
                    let agent = agent_issue_selected()
                        .then(require_agent_work_credentials)
                        .transpose()?;
                    let mut collection = None;
                    let mut resolve = |label, reference: &IssueReference| {
                        if agent.is_some() {
                            let IssueReference::Id(id) = reference else {
                                anyhow::bail!("agent duplicate edits require issue UUIDs");
                            };
                            Ok(*id)
                        } else {
                            project.resolve_duplicate_relation(label, reference, &mut collection)
                        }
                    };
                    let (issue, edit) = match command {
                        Duplicate::Add { issue, target } => (
                            resolve("alias", &issue)?,
                            ChangeDuplicate::Add {
                                target: resolve("target", &target)?,
                            },
                        ),
                        Duplicate::Move { issue, from, to } => (
                            resolve("alias", &issue)?,
                            ChangeDuplicate::Move {
                                from: resolve("from", &from)?,
                                to: resolve("to", &to)?,
                            },
                        ),
                        Duplicate::Remove { issue, target } => (
                            resolve("alias", &issue)?,
                            ChangeDuplicate::Remove {
                                target: resolve("target", &target)?,
                            },
                        ),
                    };
                    let collection = collection.as_deref().unwrap_or("/v1/issues");
                    let path = format!("{collection}/{issue}/duplicate");
                    let request = match agent {
                        Some((run, execution, key)) => api
                            .post(&path, &key, &edit)
                            .query(&[("run_id", run), ("execution_id", execution)]),
                        None => api.post(&path, &key, &edit),
                    };
                    client::request(request)?;
                    return Ok(());
                }
                Issue::Usage { id, run } => {
                    let path = project.owner_issue_path(&id)?;
                    client::request(api.get(&format!("{path}/runs/{run}/usage"), &key))?
                }
                Issue::Show { id, run } => {
                    let path = project.owner_issue_path(&id)?;
                    let path = match run {
                        Some(run) => format!("{path}/runs/{run}"),
                        None => path,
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
