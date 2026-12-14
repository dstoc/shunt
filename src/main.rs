mod agent_cli;
mod api_key;
mod artifacts;
mod auth;
mod backup;
mod cli_config;
mod cli_help;
mod cli_input;
mod client;
mod credentials;
mod deployment;
mod executor;
mod integration_grant;
mod integration_key;
mod issue_comments;
mod issue_consent;
mod issue_create;
mod issue_edit;
mod issue_labels;
mod issue_list;
mod issue_reference;
mod member_enrollment;
mod owner_context;
mod owner_journal;
mod project_pause;
mod recovery;
mod restore;
mod run_logs;
mod runner_config;
mod runner_pickup;
mod runner_registration;
mod server;
mod store;
mod supervisor;
mod workflow_watch;

use std::ffi::OsString;

use anyhow::{Context, Result};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use issue_reference::{ConfiguredProject, IssueReference, RunIssueScope};
use shunt::protocol::{
    ChangeRelation, ConfirmHandoff, CreateIssue, DirectMove, LifecycleAction, ProposeIssue, Review,
    ReviewDecision, TakeClaimAction,
};
use uuid::Uuid;

mod routing_cli;
mod usage_export;

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Output {
    Json,
    Table,
}

#[derive(Parser)]
#[command(version, about = "Self-hosted work orchestration")]
struct Cli {
    /// Format ordinary results (default: json). Table is supported by selected reads.
    #[arg(long, global = true, value_enum)]
    output: Option<Output>,
    /// Alias for --output json.
    #[arg(long, global = true, conflicts_with = "output", hide = true)]
    json: bool,
    /// Instance ID in a deployment.
    #[arg(long, env = "SHUNT_INSTANCE", hide_env = true, global = true)]
    instance: Option<deployment::Id>,
    /// Project reference as instance/project.
    #[arg(long)]
    project: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve a private MCP connection.
    ///
    /// The upstream Shunt API must use an HTTPS origin or a numeric loopback
    /// HTTP origin (default: http://127.0.0.1:3000).
    Mcp {
        /// Path to the MCP configuration file.
        #[arg(long)]
        config: std::path::PathBuf,
    },
    /// Start the Shunt HTTP server.
    Serve(server::Options),
    /// Manage agent runs.
    Agent {
        #[command(subcommand)]
        command: agent_cli::Command,
    },
    /// Read execution logs.
    Run {
        #[command(subcommand)]
        command: run_logs::Command,
    },
    /// Show client settings.
    Config,
    /// Manage scoped launch context.
    Context {
        #[command(subcommand)]
        command: owner_context::Command,
    },
    /// Manage project state journals.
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
    Artifact {
        #[command(subcommand)]
        command: artifacts::Command,
    },
    /// Discover named instances or manage a local deployment.
    Instance {
        #[command(subcommand)]
        command: deployment::Command,
    },
    /// Export settled run usage for a project and time window.
    Usage {
        #[command(subcommand)]
        command: usage_export::Command,
    },
    /// List integrations or manage their credentials and access.
    Integration {
        #[command(subcommand)]
        command: integration_grant::Command,
    },
    /// Manage instance membership.
    Member {
        #[command(subcommand)]
        command: member_enrollment::Command,
    },
    /// Manage projects and issue pickup.
    Project {
        #[command(subcommand)]
        command: project_pause::Command,
    },
    /// Run a local runner or control its pickup.
    Runner(client::RunnerConfig),
    /// Receive one launch input on stdin and execute it.
    #[command(hide = true)]
    Execute(executor::CommandConfig),
    /// List and manage workflows.
    Workflow {
        #[command(subcommand)]
        command: Workflow,
    },
    /// Show and replace the instance routing policy.
    Routing {
        #[command(subcommand)]
        command: routing_cli::Command,
    },
    /// Create, inspect, and manage issues.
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
    /// List current workflows.
    List {
        /// Continue after this workflow UUID.
        #[arg(long)]
        after: Option<Uuid>,
    },
    /// Show the current or a saved workflow definition.
    Show {
        /// Workflow UUID.
        id: Uuid,
        /// Exact revision to show.
        #[arg(long)]
        revision: Option<u32>,
    },
    /// Create a shared workflow from a JSON definition.
    Create {
        /// JSON workflow definition file, or "-" to read from stdin.
        file: std::path::PathBuf,
    },
    /// Publish an edited workflow definition.
    Edit {
        /// Workflow UUID.
        id: Uuid,
        /// JSON workflow definition file, or "-" to read from stdin.
        file: std::path::PathBuf,
    },
    /// Retire an unused workflow.
    Retire {
        /// Workflow UUID.
        id: Uuid,
        /// Current revision from workflow show.
        #[arg(long)]
        base_revision: u32,
    },
}

impl Workflow {
    fn run(self, endpoint: &str) -> Result<()> {
        use shunt::workflow_graph::{MAX_WORKFLOW_EDIT_BYTES, WorkflowDefinition};
        use std::io::Write;
        let api = client::Api::new(endpoint)?;
        let key = crate::api_key::read()?;
        let request = match self {
            Self::List { after } => {
                let request = api.get("/v1/workflows", &key);
                let request = match after {
                    Some(after) => request.query(&[("after", after)]),
                    None => request,
                };
                return print_json(&client::request_bounded(request, 64 * 1024)?);
            }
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
                    Self::List { .. } | Self::Show { .. } | Self::Retire { .. } => unreachable!(),
                };
                let limit = MAX_WORKFLOW_EDIT_BYTES * 4;
                let bytes = cli_input::file_or_stdin(file, limit, "workflow definition")?;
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
    /// Follow changes to an issue.
    Watch(workflow_watch::IssueWatch),
    /// Inspect or change your runners' consent for an issue.
    Consent(issue_consent::Cli),
    /// List eligible issues for this execution.
    #[command(hide = true)]
    Queue,
    /// Claim a candidate observed with issue queue.
    #[command(hide = true)]
    Claim {
        /// One item from issue queue as JSON.
        candidate: String,
        /// Reuse this ID when retrying the same candidate.
        #[arg(long, default_value_t = Uuid::new_v4(), hide_default_value = true)]
        request_id: Uuid,
    },
    #[command(about = "Show available workflow actions.")]
    Actions {
        /// Issue UUID, instance/project/number, or bare number in scope.
        issue: IssueReference,
    },
    /// Take a workflow action.
    Transition {
        /// Issue UUID, instance/project/number, or bare number in scope.
        #[arg(index = 1)]
        issue: IssueReference,
        /// Exact action ID from the workflow observation.
        #[arg(index = 2)]
        action: String,
        /// Issue version from issue actions.
        #[arg(long)]
        base_version: i64,
        /// Workflow revision from issue actions.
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
        /// Issue UUID, instance/project/number, or number in scope.
        id: IssueReference,
        #[command(flatten)]
        comment: issue_comments::AppendCommentArgs,
    },
    /// Read one page of issue comments.
    Comments {
        /// Issue UUID, instance/project/number, or number in scope.
        id: IssueReference,
        #[command(flatten)]
        page: issue_comments::ListComments,
    },
    /// Manage issue labels.
    Label {
        #[command(subcommand)]
        command: issue_labels::Command,
    },
    /// Edit a comment you wrote.
    CommentEdit {
        /// Issue UUID, instance/project/number, or number in scope.
        id: IssueReference,
        /// Original issue version shown on the comment.
        comment: i64,
        #[command(flatten)]
        edit: issue_comments::EditComment,
    },
    /// Read one page of comment history.
    CommentHistory {
        /// Issue UUID, instance/project/number, or number in scope.
        id: IssueReference,
        /// Original issue version shown on the comment.
        comment: i64,
        #[command(flatten)]
        page: issue_comments::ListCommentHistory,
    },
    /// Change an issue title, description, or both.
    ///
    /// Supply --title, --description, or both. Other fields stay unchanged.
    Edit {
        /// Issue UUID, instance/project/number, or number in scope.
        id: IssueReference,
        #[command(flatten)]
        edit: issue_edit::EditArgs,
    },
    /// Move an issue to another workflow state.
    ///
    /// Move between backlog, active, and terminal states without taking a workflow action.
    /// Quarantined or rejected issues cannot be moved.
    Move {
        /// Issue UUID, instance/project/number, or number in the selected project.
        id: IssueReference,
        /// Destination state UUID or exact name in the destination workflow.
        state: String,
        /// Observed issue version.
        #[arg(long)]
        base_version: i64,
        /// Destination workflow UUID or exact name. Defaults to the current workflow.
        #[arg(long = "workflow", visible_alias = "workflow-id")]
        workflow_id: Option<String>,
    },
    /// Park an issue to stop dispatch.
    Park {
        /// Issue UUID, instance/project/number, or number in scope.
        id: IssueReference,
        /// Issue version from issue show.
        #[arg(long)]
        base_version: i64,
    },
    /// Resume a parked issue.
    Resume {
        /// Issue UUID, instance/project/number, or number in scope.
        id: IssueReference,
        /// Issue version from issue show.
        #[arg(long)]
        base_version: i64,
    },
    /// Revoke an issue claim.
    Revoke {
        /// Issue UUID, instance/project/number, or number in scope.
        id: IssueReference,
        /// Claim UUID.
        #[arg(long)]
        claim: Uuid,
    },
    /// Release your claim when a dependency still blocks the issue.
    Handoff {
        /// Issue UUID, instance/project/number, or number in this run's project.
        issue: IssueReference,
        /// Issue version from issue show.
        #[arg(long)]
        base_version: i64,
    },
    /// Approve a quarantined issue.
    Approve {
        /// Issue UUID, instance/project/number, or number in scope.
        id: IssueReference,
        /// Observed issue version.
        #[arg(long)]
        base_version: i64,
    },
    /// Reject a quarantined issue.
    Reject {
        /// Issue UUID, instance/project/number, or number in scope.
        id: IssueReference,
        /// Observed issue version.
        #[arg(long)]
        base_version: i64,
    },
    /// Create an issue in the selected project.
    Create {
        /// Workflow UUID or exact name for members or integrations. Defaults to the project workflow.
        #[arg(long = "workflow", visible_alias = "workflow-id")]
        workflow_id: Option<String>,
        /// Issue title.
        title: String,
        /// Markdown description (up to 8,192 bytes). Use "-" to read from stdin.
        #[arg(long)]
        description: Option<String>,
        /// Existing prerequisite, repeatable.
        #[arg(long)]
        blocked_by: Vec<IssueReference>,
        /// Existing issue that depends on this new issue, repeatable.
        #[arg(long)]
        blocks: Vec<IssueReference>,
        /// Direct duplicate target of the new issue.
        #[arg(long)]
        duplicate_of: Option<IssueReference>,
        /// Parent issue in the same project.
        #[arg(long)]
        parent: Option<IssueReference>,
        /// Reuse this ID to retry the same creation.
        #[arg(long, default_value_t = Uuid::new_v4(), hide_default_value = true)]
        request_id: Uuid,
    },
    /// Make the first issue block the second.
    Block(BlockerArgs),
    /// Remove the first issue as a blocker of the second.
    Unblock(BlockerArgs),
    /// Manage the parent of an issue.
    Parent {
        #[command(subcommand)]
        command: RelationEdit,
    },
    /// Manage declared duplicate relations.
    Duplicate {
        #[command(subcommand)]
        command: RelationEdit,
    },
    /// Show usage for a run that claimed the issue.
    Usage {
        /// Issue UUID, instance/project/number, or number in scope.
        id: IssueReference,
        /// Run UUID.
        run: Uuid,
    },
    #[command(about = "Show an issue.")]
    Show {
        /// Issue UUID, instance/project/number, or number in the selected project.
        id: IssueReference,
        /// Show the run and its ordered logs.
        #[arg(long)]
        run: Option<Uuid>,
    },
}

#[derive(clap::Args)]
struct BlockerArgs {
    /// Prerequisite issue reference (UUID, instance/project/number, or number).
    blocker: IssueReference,
    /// Dependent issue reference (UUID, instance/project/number, or number).
    blocked: IssueReference,
}

#[derive(Subcommand)]
enum RelationEdit {
    /// Add the relation.
    Add {
        /// Source issue.
        issue: IssueReference,
        /// Target issue reference.
        target: IssueReference,
    },
    /// Change the declared target.
    Move {
        /// Source issue.
        issue: IssueReference,
        /// Current target issue reference.
        from: IssueReference,
        /// New target issue reference.
        to: IssueReference,
    },
    /// Remove the link to the target.
    Remove {
        /// Source issue.
        issue: IssueReference,
        /// Target issue reference.
        target: IssueReference,
    },
}

const AGENT_RUN: &str = "SHUNT_AGENT_RUN";
const AGENT_EXECUTION: &str = "SHUNT_AGENT_EXECUTION";

fn agent_issue_selected() -> bool {
    api_key::Kind::from_env() == Some(api_key::Kind::Run)
        || [AGENT_RUN, AGENT_EXECUTION]
            .iter()
            .any(|name| std::env::var_os(name).is_some())
}

fn agent_ids() -> Result<(Uuid, Uuid)> {
    let read = |name| {
        std::env::var(name)
            .map_err(|_| anyhow::anyhow!("configure {name} as UTF-8 in the environment"))
    };
    let parse_id =
        |name| Uuid::parse_str(&read(name)?).map_err(|_| anyhow::anyhow!("{name} must be a UUID"));
    Ok((parse_id(AGENT_RUN)?, parse_id(AGENT_EXECUTION)?))
}

fn agent_issue_credentials() -> Result<(Uuid, Uuid, String)> {
    let (run, execution) = agent_ids()?;
    Ok((run, execution, api_key::read()?))
}

fn require_agent_work_credentials() -> Result<(Uuid, Uuid, String)> {
    let (run, execution, key) = agent_issue_credentials()?;
    anyhow::ensure!(
        api_key::Kind::of(&key) == Some(api_key::Kind::Run),
        "this command requires a run key in SHUNT_API_KEY"
    );
    Ok((run, execution, key))
}

fn integration_issue_path(issue: &IssueReference, selector: Option<&str>) -> Result<String> {
    let (reference, project) = issue_reference::selected_issue_project(issue, selector)?;
    issue_reference::project_path(&project, |project| {
        format!("/v1/integration/projects/{project}/issues/{reference}")
    })
}

fn agent_comment_path(reference: &IssueReference, scope: &mut RunIssueScope) -> Result<String> {
    let (id, project) = scope.operand(reference)?;
    Ok(match reference {
        IssueReference::Id(_) => format!("/v1/issues/{id}/comments"),
        IssueReference::Number { .. } => {
            let project = project.unwrap_or(store::AUTO_PROJECT_ID);
            format!("/v1/projects/{project}/issues/{id}/comments")
        }
    })
}

fn path() -> OsString {
    std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into())
}

fn command_instance(
    command: &Command,
    explicit: Option<deployment::Id>,
) -> Result<Option<deployment::Id>> {
    if api_key::Kind::from_env() == Some(api_key::Kind::Integration)
        && matches!(
            command,
            Command::Agent {
                command: agent_cli::Command::List(_) | agent_cli::Command::History { .. },
            }
        )
    {
        // The project operand contains the instance. Avoid an ambient
        // instance lookup before constructing the qualified request.
        return Ok(explicit);
    }
    if explicit.is_some() {
        return Ok(explicit);
    }
    let name = match command {
        Command::Project {
            command: project_pause::Command::List { .. },
        } => "project list",
        Command::Workflow {
            command: Workflow::List { .. },
        } => "workflow list",
        Command::Workflow {
            command: Workflow::Show { .. },
        } => "workflow show",
        Command::Agent {
            command: agent_cli::Command::List(_) | agent_cli::Command::History { .. },
        } => "agent list/history",
        Command::Run { .. } => "run logs",
        Command::Member {
            command: member_enrollment::Command::List,
        } => "member list",
        Command::Integration {
            command:
                integration_grant::Command::Key {
                    command: integration_key::Command::Show { .. },
                }
                | integration_grant::Command::Grant {
                    command: integration_grant::Grant::Show { .. },
                },
        } => "integration key/grant show",
        Command::Integration {
            command: integration_grant::Command::List { .. },
        } => "integration list",
        Command::Integration { .. }
        | Command::Member {
            command:
                member_enrollment::Command::Grant { .. } | member_enrollment::Command::Revoke { .. },
        }
        | Command::Restore {
            command: Restore::Activate { .. },
        }
        | Command::Agent {
            command: agent_cli::Command::Cancel { .. },
        }
        | Command::Workflow { .. }
        | Command::Routing { .. } => {
            anyhow::bail!("select an instance with --instance or SHUNT_INSTANCE")
        }
        _ => return Ok(None),
    };
    let project = issue_reference::selected_project(None).with_context(|| {
        format!("{name} requires --instance, SHUNT_INSTANCE, or SHUNT_PROJECT=instance/project")
    })?;
    Ok(Some(issue_reference::qualified_project(&project)?.0))
}

fn main() -> Result<()> {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == client::SUPERVISE_RUN)
    {
        return client::supervise_local_run();
    }
    let mut matches = cli_help::matches(Cli::command());
    let explicit_instance =
        matches.value_source("instance") == Some(clap::parser::ValueSource::CommandLine);
    // Use the parsed flag (including its generated default), not a separate diagnostic ID.
    let mut leaf = &matches;
    while let Some((_, child)) = leaf.subcommand() {
        leaf = child;
    }
    let request_id = leaf
        .try_get_one::<Uuid>("request_id")
        .ok()
        .flatten()
        .copied();
    let cli = Cli::from_arg_matches_mut(&mut matches).unwrap_or_else(|error| error.exit());
    run_cli(cli, explicit_instance).inspect_err(|_| {
        if let Some(id) = request_id {
            eprintln!("request_id: {id}");
        }
    })
}

fn run_cli(cli: Cli, explicit_instance: bool) -> Result<()> {
    let table = cli.output == Some(Output::Table);
    if table {
        anyhow::ensure!(
            matches!(
                &cli.command,
                Command::Config
                    | Command::Issue {
                        command: Issue::List(_) | Issue::Show { run: None, .. }
                    }
                    | Command::Artifact {
                        command: artifacts::Command::List { .. } | artifacts::Command::Show { .. }
                    }
            ),
            "--output table is supported by config, issue list/show and artifact list/show only (not issue show --run)"
        );
    }
    if cli.output.is_some() || cli.json {
        anyhow::ensure!(
            !matches!(
                &cli.command,
                Command::Serve(_)
                    | Command::Execute(_)
                    | Command::Mcp { .. }
                    | Command::Artifact {
                        command: artifacts::Command::Get { .. }
                    }
                    | Command::Issue {
                        command: Issue::Watch(_)
                    }
            ) && !matches!(&cli.command, Command::Runner(r) if r.is_daemon()),
            "this command has a fixed output protocol and does not accept a result format"
        );
    }
    let human_issue_selector = !agent_issue_selected()
        && matches!(
            &cli.command,
            Command::Issue {
                command: Issue::Comment { .. }
                    | Issue::Comments { .. }
                    | Issue::Edit { .. }
                    | Issue::Consent(_)
                    | Issue::Park { .. }
                    | Issue::Resume { .. }
                    | Issue::Revoke { .. }
                    | Issue::Usage { .. }
                    | Issue::Block(_)
                    | Issue::Unblock(_)
                    | Issue::Duplicate { .. }
                    | Issue::Parent { .. }
                    | Issue::Show { run: Some(_), .. }
            }
        );
    let integration_agent_selector = api_key::Kind::from_env() == Some(api_key::Kind::Integration)
        && matches!(
            &cli.command,
            Command::Agent {
                command: agent_cli::Command::List(_) | agent_cli::Command::History { .. }
            }
        );
    anyhow::ensure!(
        cli.project.is_none()
            || (matches!(
                &cli.command,
                Command::Issue {
                    command: Issue::Queue
                }
            ) && api_key::Kind::from_env() == Some(api_key::Kind::Integration))
            || integration_agent_selector
            || human_issue_selector
            || matches!(
                &cli.command,
                Command::Context { .. }
                    | Command::Journal { .. }
                    | Command::Usage { .. }
                    | Command::Artifact { .. }
                    | Command::Issue {
                        command: Issue::List(_)
                            | Issue::Watch(_)
                            | Issue::Label { .. }
                            | Issue::Create { .. }
                            | Issue::CommentEdit { .. }
                            | Issue::CommentHistory { .. }
                            | Issue::Move { .. }
                            | Issue::Approve { .. }
                            | Issue::Reject { .. }
                            | Issue::Show { run: None, .. }
                            | Issue::Actions { .. }
                            | Issue::Transition { .. }
                    }
                    | Command::Project {
                        command: project_pause::Command::Show
                            | project_pause::Command::Pause { .. }
                            | project_pause::Command::Resume { .. }
                            | project_pause::Command::Archive { .. }
                            | project_pause::Command::Unarchive { .. }
                            | project_pause::Command::SetDefaultWorkflow { .. }
                    }
            ),
        "--project is supported only by context, journal, artifacts, usage, shared agent list/history, issue list/label/create/show/watch/queue/actions/transition/move/approve/reject/comment-edit/comment-history, and project show/pause/resume/archive/unarchive/set-default-workflow"
    );
    let instance = command_instance(&cli.command, cli.instance)?;
    if let Command::Mcp { config } = &cli.command {
        let instance = instance.context("select an instance with --instance or SHUNT_INSTANCE")?;
        let key = api_key::read()?;
        anyhow::ensure!(
            api_key::Kind::of(&key) == Some(api_key::Kind::Integration),
            "MCP requires an integration key"
        );
        let endpoint = match std::env::var(client::SERVER_ENV) {
            Ok(origin) => origin,
            Err(std::env::VarError::NotPresent) => client::DEFAULT_ORIGIN.to_owned(),
            Err(_) => anyhow::bail!("invalid Shunt origin"),
        };
        let contents =
            std::fs::read_to_string(config).context("could not read MCP configuration")?;
        let config: shunt_mcp::Config =
            toml::from_str(&contents).map_err(|_| anyhow::anyhow!("invalid MCP configuration"))?;
        return tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?
            .block_on(shunt_mcp::serve(config, &endpoint, instance.as_str(), key));
    }
    let instance_selected = instance.is_some();
    client::select_instance(instance)?;
    let configured_server = std::env::var_os(client::SERVER_ENV);
    let server = || {
        configured_server
            .as_deref()
            .map_or(Ok(client::DEFAULT_ORIGIN), |value| {
                value.to_str().context(
                    "invalid API origin from SHUNT_SERVER. Expected an HTTP or HTTPS origin.",
                )
            })
    };
    let server_source = if configured_server.is_some() {
        client::SERVER_ENV
    } else {
        "default"
    };
    match cli.command {
        Command::Mcp { .. } => unreachable!("handled above"),
        Command::Config => cli_config::run(server()?, server_source, table),
        Command::Context { command } => {
            command.run(server()?, cli.project.as_deref(), instance_selected)
        }
        Command::Journal { command } => {
            command.run(server()?, cli.project.as_deref(), explicit_instance)
        }
        Command::Artifact { command } => command.run(server()?, cli.project.as_deref(), table),
        Command::Instance { command } => command.run(server),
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
        Command::Agent { command } => command.run(server()?, cli.project.as_deref()),
        Command::Run { command } => {
            command.run(server()?, cli.json || cli.output == Some(Output::Json))
        }
        Command::Usage { command } => command.run(server()?, cli.project.as_deref()),
        Command::Integration { command } => command.run(server()?),
        Command::Member {
            command: member_enrollment::Command::Key { key_file },
        } => member_enrollment::generate(&key_file),
        Command::Member { command } => command.run(server()?),
        Command::Project { command } => command.run(server()?, cli.project.as_deref()),
        Command::Runner(config) => config.run(server),
        Command::Execute(config) => executor::execute(server()?, config),
        Command::Workflow { command } => command.run(server()?),
        Command::Routing { command } => command.run(server()?),
        Command::Issue {
            command:
                Issue::Handoff {
                    issue,
                    base_version,
                },
        } => {
            let api = client::Api::new(server()?)?;
            let (run, execution_id, key) = agent_issue_credentials()?;
            let mut scope = RunIssueScope::default();
            let (issue, project) = scope.operand(&issue)?;
            let request = api.post(
                &format!("/v1/agents/{run}/issues/{issue}/handoff"),
                &key,
                &ConfirmHandoff {
                    execution_id,
                    base_version,
                },
            );
            let request = match project {
                Some(project) => request.query(&[("project", project)]),
                None => request,
            };
            print_json(&client::request_action(scope.apply(request))?)
        }
        Command::Issue { command } => {
            let api = client::Api::new(server()?)?;
            let command = match command {
                Issue::Queue => {
                    let key = api_key::read()?;
                    if api_key::Kind::of(&key) == Some(api_key::Kind::Integration) {
                        return workflow_watch::integration_queue(
                            &api,
                            &key,
                            cli.project.as_deref(),
                        );
                    }
                    anyhow::ensure!(
                        api_key::Kind::of(&key) == Some(api_key::Kind::Run),
                        "issue queue requires an integration or run key"
                    );
                    let (run, execution_id) = agent_ids()?;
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
                    anyhow::ensure!(
                        cli.project.is_none()
                            || matches!(
                                api_key::Kind::from_env(),
                                Some(api_key::Kind::Owner | api_key::Kind::Integration)
                            ) && !agent_issue_selected(),
                        "--project is not supported for these issue actions"
                    );
                    if agent_issue_selected() {
                        let (run, execution_id, key) = require_agent_work_credentials()?;
                        let mut scope = RunIssueScope::default();
                        let (issue, project) = scope.operand(&issue)?;
                        let request = api
                            .get(&format!("/v1/agents/{run}/issues/{issue}/workflow"), &key)
                            .query(&[("execution_id", execution_id)]);
                        let request = match project {
                            Some(project) => request.query(&[("project", project)]),
                            None => request,
                        };
                        return print_json(&client::request_action(scope.apply(request))?);
                    }
                    let key = api_key::read()?;
                    let path = if api_key::Kind::of(&key) == Some(api_key::Kind::Owner) {
                        ConfiguredProject {
                            api: &api,
                            owner_key: &key,
                        }
                        .owner_show_path(&issue, cli.project.as_deref())?
                    } else if api_key::Kind::of(&key) == Some(api_key::Kind::Integration) {
                        integration_issue_path(&issue, cli.project.as_deref())?
                    } else {
                        anyhow::bail!("this credential cannot inspect issue actions")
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
                    anyhow::ensure!(
                        cli.project.is_none()
                            || matches!(
                                api_key::Kind::from_env(),
                                Some(api_key::Kind::Owner | api_key::Kind::Integration)
                            ) && !agent_issue_selected(),
                        "--project is not supported for these issue transitions"
                    );
                    if api_key::Kind::from_env() == Some(api_key::Kind::Owner) {
                        anyhow::ensure!(
                            shunt::workflow::valid_id(&action),
                            "invalid workflow action ID"
                        );
                        let key = api_key::read()?;
                        let project = ConfiguredProject {
                            api: &api,
                            owner_key: &key,
                        };
                        let path =
                            project.owner_scoped_issue_path(&issue, cli.project.as_deref())?;
                        let body = LifecycleAction {
                            base_version,
                            workflow_revision,
                            evidence_versions,
                        };
                        return print_json(&client::request_action(api.post(
                            &format!("{path}/transition/{action}"),
                            &key,
                            &body,
                        ))
                        .context("transition failed; inspect the same issue with shunt issue actions")?);
                    }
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
                        let path = integration_issue_path(&issue, cli.project.as_deref())?;
                        let key = api_key::read()?;
                        let result = client::request_action(api.post(
                            &format!("{path}/transition/{action}"),
                            &key,
                            &body,
                        ))
                        .context("transition failed; inspect the workflow again")?;
                        return print_json(&result);
                    }
                    let (run, execution_id, key) = require_agent_work_credentials()?;
                    let mut scope = RunIssueScope::default();
                    let (issue, project) = scope.operand(&issue)?;
                    let request = api.post(
                        &format!("/v1/agents/{run}/issues/{issue}/action"),
                        &key,
                        &store::agent_work::Act {
                            execution_id,
                            action,
                            body,
                        },
                    );
                    let request = match project {
                        Some(project) => request.query(&[("project", project)]),
                        None => request,
                    };
                    return print_json(&client::request_action(scope.apply(request))?);
                }
                Issue::Watch(watch) => {
                    let key = api_key::read()?;
                    return match api_key::Kind::of(&key) {
                        Some(api_key::Kind::Run) => {
                            let (run, execution, key) = require_agent_work_credentials()?;
                            watch.run_for_agent(
                                &api,
                                (run, execution),
                                &key,
                                cli.project.as_deref(),
                            )
                        }
                        Some(api_key::Kind::Owner) => watch.run_for_user(
                            &api,
                            &key,
                            cli.project.as_deref(),
                            instance_selected,
                        ),
                        Some(api_key::Kind::Integration) => {
                            watch.run_for_integration(&api, &key, cli.project.as_deref())
                        }
                        _ => anyhow::bail!("issue watch is not available for these credentials"),
                    };
                }
                Issue::List(options) if agent_issue_selected() => {
                    anyhow::ensure!(
                        cli.project.is_none(),
                        "agent issue list does not support --project"
                    );
                    let (run, execution, key) = require_agent_work_credentials()?;
                    return options.run_for_agent(
                        table,
                        api.get("/v1/issues", &key)
                            .query(&[("run_id", run), ("execution_id", execution)]),
                    );
                }
                Issue::Comments { id, page } if agent_issue_selected() => {
                    let (run, execution, key) = require_agent_work_credentials()?;
                    let mut scope = RunIssueScope::default();
                    let path = agent_comment_path(&id, &mut scope)?;
                    let request = api
                        .get(&path, &key)
                        .query(&[("run_id", run), ("execution_id", execution)])
                        .query(&page);
                    return print_json(&client::request(scope.apply(request))?);
                }
                Issue::Show { id, run } if agent_issue_selected() => {
                    anyhow::ensure!(run.is_none(), "agent issue show does not support --run");
                    let (run, execution, key) = agent_issue_credentials()?;
                    let mut scope = RunIssueScope::default();
                    let (reference, project) =
                        scope.operand_with_selector(&id, cli.project.as_deref())?;
                    let path = if let Some(project) = project {
                        format!("/v1/projects/{project}/issues/{reference}")
                    } else if matches!(id, IssueReference::Id(_)) {
                        format!("/v1/issues/{reference}")
                    } else {
                        format!("/v1/projects/{}/issues/{reference}", store::AUTO_PROJECT_ID)
                    };
                    let request = api
                        .get(&path, &key)
                        .query(&[("run_id", run), ("execution_id", execution)]);
                    return show_issue(&client::request(scope.apply(request))?, table);
                }
                Issue::Comment { id, comment } if agent_issue_selected() => {
                    let (run, execution, key) = agent_issue_credentials()?;
                    let comment = comment.resolve_cli_body()?;
                    let mut scope = RunIssueScope::default();
                    let path = agent_comment_path(&id, &mut scope)?;
                    let request = api
                        .post(&path, &key, &comment)
                        .query(&[("run_id", run), ("execution_id", execution)]);
                    let bytes = client::request(scope.apply(request))
                        .context("comment failed. Inspect with `shunt issue show` using the same issue reference and agent environment")?;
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
                Issue::List(options) => {
                    return options.run(&project, cli.project.as_deref(), table);
                }
                Issue::Comment { id, comment } => {
                    let comment = comment.resolve_cli_body()?;
                    let path = project.owner_show_path(&id, cli.project.as_deref())?;
                    client::request(api.post(&format!("{path}/comments"), &key, &comment))
                        .with_context(|| {
                            if api_key::Kind::of(&key) == Some(api_key::Kind::Integration) {
                                "comment failed. Inspect with `shunt issue actions` using the same issue reference".into()
                            } else {
                                format!("comment failed. Fetch the current issue with GET {path}")
                            }
                        })?
                }
                Issue::Comments { id, page } => {
                    let path = project.owner_show_path(&id, cli.project.as_deref())?;
                    client::request(api.get(&format!("{path}/comments"), &key).query(&page))?
                }
                Issue::Label { command } => return command.run(&project, cli.project.as_deref()),
                Issue::CommentEdit { id, comment, edit } => {
                    anyhow::ensure!(
                        api_key::Kind::of(&key) == Some(api_key::Kind::Owner),
                        "only direct users can edit comments"
                    );
                    let path = project.owner_scoped_issue_path(&id, cli.project.as_deref())?;
                    let edit = edit.resolve_cli_body()?;
                    client::request(
                        api.request(
                            reqwest::Method::PATCH,
                            &format!("{path}/comments/{comment}"),
                            &key,
                        )
                        .json(&edit),
                    )?
                }
                Issue::CommentHistory { id, comment, page } => {
                    anyhow::ensure!(
                        matches!(
                            api_key::Kind::of(&key),
                            Some(api_key::Kind::Owner | api_key::Kind::Integration)
                        ),
                        "comment history is not available with this credential"
                    );
                    let path = project.owner_scoped_issue_path(&id, cli.project.as_deref())?;
                    client::request(
                        api.get(&format!("{path}/comments/{comment}/history"), &key)
                            .query(&page),
                    )?
                }
                Issue::Edit { id, edit } => {
                    let path = project.owner_show_path(&id, cli.project.as_deref())?;
                    client::request(
                        api.request(reqwest::Method::PATCH, &path, &key)
                            .json(&edit.resolve()?),
                    )
                    .context(
                        "edit failed. Inspect the same project-qualified issue before retrying",
                    )?;
                    return Ok(());
                }
                Issue::Move {
                    id,
                    state,
                    base_version,
                    workflow_id,
                } => {
                    let path = project.owner_scoped_issue_path(&id, cli.project.as_deref())?;
                    client::request_issue_move(api.post(
                        &format!("{path}/move"),
                        &key,
                        &DirectMove {
                            state,
                            base_version,
                            workflow_id,
                        },
                    ))?;
                    return Ok(());
                }
                Issue::Consent(options) => {
                    let path = project.owner_show_path(&options.id, cli.project.as_deref())?;
                    let path = format!("{path}/runner-consent");
                    let request = if options.allow || options.deny {
                        api.request(reqwest::Method::PUT, &path, &key).json(
                            &issue_consent::SetConsent {
                                base_version: options
                                    .base_version
                                    .context("provide the observed issue version")?,
                                allowed: options.allow,
                            },
                        )
                    } else {
                        anyhow::ensure!(
                            options.base_version.is_none(),
                            "provide --allow or --deny to change consent"
                        );
                        api.get(&path, &key)
                    };
                    return print_json(&client::request_action(request)?);
                }
                Issue::Park { id, base_version } => {
                    let path = project.owner_show_path(&id, cli.project.as_deref())?;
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
                    let path = project.owner_scoped_issue_path(&id, cli.project.as_deref())?;
                    client::request(api.post(
                        &format!("{path}/resume"),
                        &key,
                        &serde_json::json!({"base_version": base_version}),
                    ))
                    .with_context(|| {
                        format!("resume failed. Fetch the current issue with GET {path}")
                    })?;
                    return Ok(());
                }
                Issue::Handoff { .. }
                | Issue::Queue
                | Issue::Watch(_)
                | Issue::Claim { .. }
                | Issue::Actions { .. }
                | Issue::Transition { .. } => unreachable!(),
                Issue::Revoke { id, claim } => {
                    let path = project.owner_show_path(&id, cli.project.as_deref())?;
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
                    let path = project.owner_scoped_issue_path(id, cli.project.as_deref())?;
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
                    workflow_id,
                    title,
                    description,
                    request_id,
                    blocked_by,
                    blocks,
                    duplicate_of,
                    parent,
                } => {
                    anyhow::ensure!(
                        workflow_id.is_none()
                            || matches!(
                                api_key::Kind::of(&key),
                                Some(api_key::Kind::Owner | api_key::Kind::Integration)
                            ),
                        "issue create does not accept --workflow-id or --workflow in this context"
                    );
                    let description = issue_create::description(description)?;
                    if agent_issue_selected() {
                        let (run, execution_id, key) = require_agent_work_credentials()?;
                        anyhow::ensure!(
                            cli.project.is_none() && duplicate_of.is_none(),
                            "agent issue create does not accept --project or --duplicate-of"
                        );
                        let mut scope = RunIssueScope::default();
                        let parent = parent.as_ref().map(|r| scope.wire(r)).transpose()?;
                        let mut run_relations = |refs: Vec<IssueReference>| {
                            refs.into_iter()
                                .map(|reference| scope.wire(&reference))
                                .collect::<Result<_>>()
                        };
                        let body = ProposeIssue {
                            parent,
                            execution_id,
                            request_id,
                            title,
                            description,
                            blocked_by: run_relations(blocked_by)?,
                            blocks: run_relations(blocks)?,
                        };
                        let request = api.post(&format!("/v1/agents/{run}/issues"), &key, &body);
                        let bytes = client::request_action(scope.apply(request))?;
                        print_json(&bytes)?;
                        eprintln!("Submitted for approval.");
                        return Ok(());
                    }
                    let scope = project.resolve_owner_project(cli.project.as_deref())?;
                    let path = project.owner_collection_path(Some(&scope))?;
                    let body = CreateIssue {
                        workflow_id,
                        title,
                        description,
                        parent: parent
                            .as_ref()
                            .map(|issue| project.wire_in_project(issue, &scope))
                            .transpose()?,
                        duplicate_of: duplicate_of
                            .as_ref()
                            .map(|issue| project.wire_in_project(issue, &scope))
                            .transpose()?,
                        request_id,
                        blocked_by: blocked_by
                            .iter()
                            .map(|issue| project.wire_in_project(issue, &scope))
                            .collect::<Result<_>>()?,
                        blocks: blocks
                            .iter()
                            .map(|issue| project.wire_in_project(issue, &scope))
                            .collect::<Result<_>>()?,
                    };
                    client::request_issue_selection(api.post(&path, &key, &body))?
                }
                Issue::Block(ref args) | Issue::Unblock(ref args) => {
                    let method = if matches!(command, Issue::Block(_)) {
                        reqwest::Method::PUT
                    } else {
                        reqwest::Method::DELETE
                    };
                    let agent = (api_key::Kind::of(&key) == Some(api_key::Kind::Run))
                        .then(require_agent_work_credentials)
                        .transpose()?;
                    let mut run_scope = RunIssueScope::default();
                    let ((dependent, dp), (prerequisite, pp)) = if agent.is_some() {
                        let (dep, dp) = run_scope.operand(&args.blocked)?;
                        let (pre, pp) = run_scope.operand(&args.blocker)?;
                        ((dep, dp.map(str::to_owned)), (pre, pp.map(str::to_owned)))
                    } else {
                        (
                            project
                                .owner_relation_operand(&args.blocked, cli.project.as_deref())?,
                            project
                                .owner_relation_operand(&args.blocker, cli.project.as_deref())?,
                        )
                    };
                    let path = format!("/v1/issues/{dependent}/blockers/{prerequisite}");
                    let (path, dp, pp) = if agent.is_none() {
                        let dep = dp
                            .as_deref()
                            .map(issue_reference::qualified_project)
                            .transpose()?;
                        let pre = pp
                            .as_deref()
                            .map(issue_reference::qualified_project)
                            .transpose()?;
                        let dep_instance = dep.as_ref().map(|(instance, _)| instance);
                        let pre_instance = pre.as_ref().map(|(instance, _)| instance);
                        anyhow::ensure!(
                            dep_instance
                                .zip(pre_instance)
                                .is_none_or(|(left, right)| left == right),
                            "issue relations cannot cross instances"
                        );
                        let operand_instance = dep_instance.or(pre_instance);
                        let fallback = if operand_instance.is_none() || cli.project.is_some() {
                            Some(issue_reference::selected_project(cli.project.as_deref())?)
                        } else {
                            None
                        };
                        let fallback_instance = fallback
                            .as_deref()
                            .map(issue_reference::qualified_project)
                            .transpose()?
                            .map(|(instance, _)| instance);
                        anyhow::ensure!(
                            operand_instance
                                .zip(fallback_instance.as_ref())
                                .is_none_or(|(operand, selected)| operand == selected),
                            "--project does not match the issue instance"
                        );
                        let instance = operand_instance
                            .or(fallback_instance.as_ref())
                            .context("select a project as instance/project")?;
                        let path = client::qualify_instance(instance, path)?;
                        (path, dep.map(|(_, id)| id), pre.map(|(_, id)| id))
                    } else {
                        (path, dp.as_deref(), pp.as_deref())
                    };
                    let query: Vec<_> = [("dependent_project", dp), ("prerequisite_project", pp)]
                        .into_iter()
                        .filter_map(|(name, value)| value.map(|value| (name, value)))
                        .collect();
                    let request = match agent {
                        Some((run, execution, key)) => api
                            .request(method, &path, &key)
                            .query(&query)
                            .query(&[("run_id", run), ("execution_id", execution)]),
                        None => api.request(method, &path, &key).query(&query),
                    };
                    client::request(run_scope.apply(request))?;
                    return Ok(());
                }
                relation @ (Issue::Duplicate { .. } | Issue::Parent { .. }) => {
                    let (command, endpoint) = match relation {
                        Issue::Parent { command } => (command, "parent"),
                        Issue::Duplicate { command } => (command, "duplicate"),
                        _ => unreachable!(),
                    };
                    let (issue, edit) = match command {
                        RelationEdit::Add { issue, target } => {
                            (issue, ChangeRelation::Add { target })
                        }
                        RelationEdit::Move { issue, from, to } => {
                            (issue, ChangeRelation::Move { from, to })
                        }
                        RelationEdit::Remove { issue, target } => {
                            (issue, ChangeRelation::Remove { target })
                        }
                    };
                    let request = if agent_issue_selected() {
                        let (run, execution, key) = require_agent_work_credentials()?;
                        let mut scope = RunIssueScope::default();
                        let (issue, selected) = scope.operand(&issue)?;
                        let selected = selected.unwrap_or(store::AUTO_PROJECT_ID);
                        let path = format!("/v1/projects/{selected}/issues/{issue}/{endpoint}");
                        let edit = edit.try_map(|reference| scope.wire(&reference))?;
                        scope.apply(
                            api.post(&path, &key, &edit)
                                .query(&[("run_id", run), ("execution_id", execution)]),
                        )
                    } else {
                        let mut selected = cli.project.clone();
                        let mut resolve = |reference| {
                            let (operand, scope) = project
                                .owner_relation_operand(&reference, cli.project.as_deref())?;
                            if let Some(scope) = scope {
                                if let Some(selected) = &selected {
                                    anyhow::ensure!(
                                        selected == &scope,
                                        "{endpoint} references must use the same project"
                                    );
                                }
                                selected = Some(scope);
                            }
                            Ok(operand)
                        };
                        let issue = resolve(issue)?;
                        let edit = edit.try_map(resolve)?;
                        let collection = project.owner_collection_path(selected.as_deref())?;
                        api.post(&format!("{collection}/{issue}/{endpoint}"), &key, &edit)
                    };
                    client::request(request)?;
                    return Ok(());
                }
                Issue::Usage { id, run } => {
                    let path = project.owner_show_path(&id, cli.project.as_deref())?;
                    client::request(api.get(&format!("{path}/runs/{run}/usage"), &key))?
                }
                Issue::Show { id, run } => {
                    anyhow::ensure!(
                        run.is_none() || api_key::Kind::of(&key) == Some(api_key::Kind::Owner),
                        "issue show does not support --run with this credential"
                    );
                    let path = match run {
                        Some(run) => {
                            let path = project.owner_show_path(&id, cli.project.as_deref())?;
                            format!("{path}/runs/{run}")
                        }
                        None => project.owner_show_path(&id, cli.project.as_deref())?,
                    };
                    return show_issue(&client::request(api.get(&path, &key))?, table);
                }
            };
            print_json(&bytes)
        }
    }
}

// Render only fields actually supplied by this credential's issue view.
fn show_issue(bytes: &[u8], table: bool) -> Result<()> {
    if !table {
        return print_json(bytes);
    }
    write_issue_detail(std::io::stdout().lock(), bytes)
}

fn write_issue_detail(mut out: impl std::io::Write, bytes: &[u8]) -> Result<()> {
    let detail: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(bytes)?;
    for (key, label) in [
        ("issue_id", "Issue"),
        ("number", "Number"),
        ("title", "Title"),
        ("description", "Description"),
        ("workflow_name", "Workflow"),
        ("workflow_id", "Workflow ID"),
        ("workflow_state_name", "State"),
        ("workflow_state", "State ID"),
        (
            if detail.contains_key("workflow_state_kind") {
                "workflow_state_kind"
            } else {
                "workflow_state_category"
            },
            "Category",
        ),
        ("effective_status", "Status"),
        ("version", "Version"),
    ] {
        if let Some(value) = detail.get(key).filter(|v| !v.is_null()) {
            let text = value
                .as_str()
                .map(|s| s.escape_debug().to_string())
                .unwrap_or_else(|| value.to_string());
            writeln!(out, "{label:<12} {text}")?;
        }
    }
    Ok(())
}

fn print_json(bytes: &[u8]) -> Result<()> {
    let value: serde_json::Value = serde_json::from_slice(bytes)?;
    // A write may already be committed when its receipt cannot reach stdout.
    use std::io::Write;
    writeln!(
        std::io::stdout().lock(),
        "{}",
        serde_json::to_string_pretty(&value)?
    )
    .context("could not write Shunt response to stdout")?;
    Ok(())
}

#[cfg(test)]
mod issue_detail_table_tests {
    use super::*;

    #[test]
    fn shows_display_names_and_ids_separately_without_printing_unsupplied_fields() -> Result<()> {
        for category_key in ["workflow_state_kind", "workflow_state_category"] {
            let mut detail = serde_json::json!({
                "workflow_name": "Application work",
                "workflow_id": "workflow-id",
                "workflow_state_name": "Review",
                "workflow_state": "state-id",
                "effective_status": "parked",
                "description": null,
                "private_detail": "never print this",
            });
            detail[category_key] = serde_json::json!("active");
            let mut output = vec![];
            write_issue_detail(&mut output, &serde_json::to_vec(&detail)?)?;
            let text = String::from_utf8(output)?;
            for (label, value) in [
                ("Workflow", "Application work"),
                ("Workflow ID", "workflow-id"),
                ("State", "Review"),
                ("State ID", "state-id"),
                ("Category", "active"),
                ("Status", "parked"),
            ] {
                assert!(
                    text.lines()
                        .any(|line| line == format!("{label:<12} {value}")),
                    "{text}"
                );
            }
            assert!(!text.contains("Description"), "{text}");
            assert!(!text.contains("never print this"), "{text}");
        }
        Ok(())
    }
}
