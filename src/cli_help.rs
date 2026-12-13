use std::{any::TypeId, collections::HashSet};

use clap::error::ErrorKind;
use clap::{Arg, ArgAction, Command};
use shunt::protocol::{AgentHandoff, ClaimWorkflow, Created, ExternalWorkflow, WorkflowView};
use shunt::workflow_graph::{WorkflowDefinition, WorkflowPage};
use ts_rs::{Config, TS, TypeVisitor};
use uuid::Uuid;

use crate::{
    api_key::Kind,
    artifacts::{NamePage, Receipt, Version, VersionPage},
    cli_config::ConfigReport,
    executor::ExecutorInput,
    integration_grant::GrantView,
    issue_comments::{CommentEditReceipt, CommentHistory, CommentPage, CommentReceipt},
    issue_list::IssuePage,
    owner_context::Item,
    project_pause::{ProjectPage, ProjectRecord, ProjectView},
    runner_pickup::{Pickup, PickupStatus},
    server::{AgentCommentPage, activity::Frame as WatchFrame},
    store::{
        IssueRunHistory, IssueUsage, OwnerIssueDetail,
        agent_controls::{AgentListEntry, SettledAgentPage},
        agent_work::Candidate,
        agents::{ActionReceipt, AgentHistory},
        context::{ContextItemRecord, ContextRevisionReceipt, owner::ContextPage},
        issues::AgentIssueDetail,
        journals::{JournalVersionRecord, JournalWriteReceipt, LiveJournal, owner::JournalPage},
        restore::RestoreStatus,
        shared_runs::{SharedRunDetail, SharedRunPage, SharedUsage, SharedUsagePage},
        usage_export::UsagePage,
    },
};

pub(crate) fn matches(command: Command) -> clap::ArgMatches {
    let command = enrich(command);
    match command.clone().try_get_matches() {
        Ok(matches) => matches,
        Err(error) => {
            if matches!(
                error.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
            ) && let Some(kind) = Kind::from_env()
                && let Err(contextual) = for_kind(command, kind).try_get_matches()
                && contextual.kind() == error.kind()
            {
                contextual.exit();
            }
            error.exit();
        }
    }
}

fn enrich(command: Command) -> Command {
    command
        .mut_subcommand("config", |config| {
            typed_help::<ConfigReport>(
                config,
                "JSON Output (default)\nWorks offline.",
                None,
            )
        })
        .mut_subcommand("restore", |restore| {
            restore.mut_subcommands(|sub| match sub.get_name() {
                "status" => typed_help::<RestoreStatus>(
                    sub,
                    "JSON Output\nA null restore_id means dispatch is not held after restore.",
                    None,
                ),
                "activate" => typed_help::<RestoreStatus>(
                    sub,
                    "JSON Output\nAfter fencing the original deployment, pass the ID from restore status.\nA successful activation returns a null restore_id.",
                    None,
                ),
                _ => sub,
            })
        })
        .mut_subcommand("usage", |usage| {
            usage.mut_subcommand("export", |export| {
                typed_help::<UsagePage>(
                    export,
                    "JSON Output\nPass next_cursor back with the same project and time window.\nRecorded usage includes the raw reporter payload.",
                    None,
                )
            })
        })
        .mut_subcommand("execute", |execute| {
            typed_help::<ExecutorInput>(
                execute,
                "JSON Input (stdin)\nPass one launch input and close stdin.\nThe execution UUID is printed on stdout as plain text.",
                None,
            )
        })
        .mut_subcommand("member", |member| {
            member.mut_subcommands(|command| match command.get_name() {
                "key" => typed_help::<crate::member_enrollment::Fingerprint>(command, "JSON Output", None),
                "keys" => command.mut_subcommands(|sub| {
                    if sub.get_name() == "list" {
                        typed_help::<Vec<crate::member_enrollment::KeyView>>(sub, "JSON Output", None)
                    } else {
                        typed_help::<crate::member_enrollment::KeyView>(sub, "JSON Output", None)
                    }
                }),
                "list" => typed_help::<Vec<crate::store::execution_access::Member>>(command, "JSON Output", Some("Members")),
                "grant" | "revoke" => typed_help::<crate::store::execution_access::Member>(command, "JSON Output", None),
                _ => command,
            })
        })
        .mut_subcommand("issue", |issue| {
            issue
                .mut_subcommand("list", |list| with_json_help(list, list_json_help()))
                .mut_subcommand("consent", |consent| {
                    typed_help::<crate::issue_consent::Consent>(consent,"JSON Output",Some("RunnerConsent"))
                })
                .mut_subcommand("watch", |watch| {
                    typed_help::<crate::server::issue_watch::Frame<'static>>(
                        watch, "JSON Output\nOne object per line.", None)
                })
                .mut_subcommand("claim", |claim| with_json_help(claim, claim_json_help()))
                .mut_subcommand("queue", |queue| {
                    with_json_help(
                        queue,
                        format!(
                            "JSON Output\nPass one row unchanged as the CANDIDATE argument to issue claim.\n\n{}",
                            json_types::<Vec<Candidate>>(Some("IssueQueue")),
                        ),
                    )
                })
        })
        .mut_subcommand("artifact", artifact_help)
        .mut_subcommand("workflow", |workflow| workflow.mut_subcommands(workflow_help))
        .mut_subcommand("routing", |routing| {
            routing.mut_subcommands(|sub| typed_help::<shunt::protocol::Policy>(
                sub, "JSON Output\nAn empty source means no policy is installed.", None))
        })
        .mut_subcommand("integration", |integration| {
            integration.mut_subcommand("list", |list| {
                typed_help::<crate::integration_key::IntegrationPage>(
                    list,
                    "JSON Output
Pass next_after to --after to continue within the same instance.",
                    None,
                )
            }).mut_subcommand("key", |key| {
                key.mut_subcommands(|sub| typed_help::<crate::integration_key::KeyView>(
                    sub, "JSON Output\nThe bearer is never written to stdout.", None
                ))
            }).mut_subcommand("grant", |grant| {
                grant.mut_subcommands(|sub| match sub.get_name() {
                    "show" | "set" | "revoke" => typed_help::<GrantView>(
                        sub,
                        "JSON Output\nPass version back unchanged when replacing or revoking the grant.",
                        None,
                    ),
                    _ => sub,
                })
            })
        })
        .mut_subcommand("project", |project| project.mut_subcommands(project_help))
        .mut_subcommand("context", |context| context.mut_subcommands(context_help))
        .mut_subcommand("journal", |journal| journal.mut_subcommands(journal_help))
        .mut_subcommand("instance", |instance| instance.mut_subcommands(|sub| match sub.get_name() {
            "list" => typed_help::<Vec<String>>(sub, "JSON Output", Some("InstanceIds")),
            "init" => typed_help::<crate::deployment::Initialized>(sub, "JSON Output", None),
            "create" => typed_help::<crate::deployment::Provisioned>(sub, "JSON Output", None),
            "backup" | "verify" | "restore" => typed_help::<crate::deployment::MaintenanceReport>(sub, "JSON Output", None),
            _ => sub,
        }))
}

fn artifact_help(command: Command) -> Command {
    command
        .mut_subcommands(|sub| match sub.get_name() {
            "list" => typed_help::<NamePage>(sub, "JSON Output (default)\nUse --output table for a human-readable view. Pass next_after to --after.", None),
            "show" => typed_help::<VersionPage>(sub, "JSON Output (default)\nUse --output table for a human-readable view.\nA null next_before means there are no older versions.", None),
            "current" => typed_help::<Version>(sub, "JSON Output", None),
            "attach" | "reaffirm" => typed_help::<Receipt>(sub, "JSON Output", None),
            _ => sub,
        })
}

const WORKFLOW_INPUT: &str = "Unknown fields are rejected.\n\
    Input also accepts null for description, actors, kind, and content_type_prefix.";

fn workflow_help(command: Command) -> Command {
    let revision = match command.get_name() {
        "list" => {
            return typed_help::<WorkflowPage>(
                command,
                "JSON Output\nPass next_after to --after.",
                None,
            );
        }
        "show" => return typed_help::<WorkflowDefinition>(command, "JSON Output", None),
        "create" => "Omit revision when creating a workflow.",
        "edit" => "Use the revision from workflow show.",
        _ => return command,
    };
    with_json_help(
        command,
        format!(
            "JSON Input (FILE)\n{revision}\n{WORKFLOW_INPUT}\n\nJSON Output\nThe published definition includes its saved revision.\n\n{}",
            json_types::<WorkflowDefinition>(None),
        ),
    )
}

fn project_help(command: Command) -> Command {
    match command.get_name() {
        "list" => {
            typed_help::<ProjectPage>(command, "JSON Output\nPass next_after to --after.", None)
        }
        "create" => typed_help::<ProjectRecord>(command, "JSON Output", None),
        "show" | "set-default-workflow" | "pause" | "resume" | "archive" | "unarchive" => {
            typed_help::<ProjectView>(command, "JSON Output", None)
        }
        _ => command,
    }
}

fn context_help(command: Command) -> Command {
    match command.get_name() {
        "list" => {
            typed_help::<ContextPage>(command, "JSON Output\nPass next_cursor to --cursor.", None)
        }
        "show" => typed_help::<ContextItemRecord>(
            command,
            "JSON Output\nA deleted revision has a null payload.",
            None,
        ),
        "delete" => typed_help::<ContextRevisionReceipt>(command, "JSON Output", None),
        "put" => {
            let config = json_config();
            let mut types = Definitions::new(&config);
            types.visit::<Item>();
            let input = types.take();
            types.visit::<ContextRevisionReceipt>();
            with_json_help(
                command,
                format!(
                    "JSON Input (--file)\nUnknown fields are rejected.\nOmit required in a prompt to use true.\nA repository reference can be omitted or null.\n\n{input}\n\nJSON Output\n{}",
                    types.take(),
                ),
            )
        }
        _ => command,
    }
}

fn journal_help(command: Command) -> Command {
    match command.get_name() {
        "history" => {
            typed_help::<JournalPage>(command, "JSON Output\nPass next_cursor to --cursor.", None)
        }
        "append" | "rewrite" => typed_help::<JournalWriteReceipt>(command, "JSON Output", None),
        "show" => with_json_help(
            command,
            format!(
                "JSON Output\nWithout --version, returns LiveJournal.\nWith --version, returns JournalVersionRecord.\n\n{}\n\n{}",
                json_types::<LiveJournal>(None),
                json_types::<JournalVersionRecord>(None),
            ),
        ),
        _ => command,
    }
}

fn typed_help<T: TS + 'static>(command: Command, heading: &str, alias: Option<&str>) -> Command {
    with_json_help(command, format!("{heading}\n\n{}", json_types::<T>(alias)))
}

fn with_json_help(command: Command, help: String) -> Command {
    // Adding long help would otherwise change Clap's existing short-help hint.
    let command = if command.get_arguments().any(|arg| arg.get_id() == "help") {
        command
    } else {
        command
            .disable_help_flag(true)
            .next_display_order(None)
            .arg(
                Arg::new("help")
                    .short('h')
                    .long("help")
                    .action(ArgAction::Help)
                    .help("Print help"),
            )
    };
    command.after_long_help(help)
}

fn json_config() -> Config {
    // Serde emits i64 and u64 as JSON numbers. TS's default is bigint.
    Config::new().with_large_int("number")
}

struct Definitions<'a> {
    config: &'a Config,
    seen: HashSet<TypeId>,
    declarations: Vec<String>,
}

impl<'a> Definitions<'a> {
    fn new(config: &'a Config) -> Self {
        Self {
            config,
            seen: HashSet::new(),
            declarations: Vec::new(),
        }
    }

    fn take(&mut self) -> String {
        // Keep the root first and make dependency order independent of the visitor.
        if let Some((_, dependencies)) = self.declarations.split_first_mut() {
            dependencies.sort_unstable();
        }
        let declarations = self.declarations.join("\n\n");
        self.declarations.clear();
        declarations
    }
}

impl TypeVisitor for Definitions<'_> {
    fn visit<T: TS + 'static + ?Sized>(&mut self) {
        if T::output_path().is_some() && self.seen.insert(TypeId::of::<T>()) {
            let declaration = wrap_unions(format_record(T::decl(self.config)));
            // Recursive JsonValue can be visited through two Rust types.
            if !self.declarations.contains(&declaration) {
                self.declarations.push(declaration);
            }
            T::visit_dependencies(self);
        }
    }
}

fn json_types<T: TS + 'static>(alias: Option<&str>) -> String {
    let config = json_config();
    let mut types = Definitions::new(&config);
    if let Some(alias) = alias {
        types
            .declarations
            .push(format!("type {alias} = {};", T::name(&config)));
        T::visit_generics(&mut types);
        T::visit_dependencies(&mut types);
    } else {
        types.visit::<T>();
    }
    types.take()
}

fn format_record(declaration: String) -> String {
    // Split only simple records whose fields cannot contain a comma. Keep
    // generated syntax intact for unions, quoted names, and richer field types.
    let Some((head, body)) = declaration.split_once(" = { ") else {
        return declaration;
    };
    let Some(body) = body.strip_suffix(", };") else {
        return declaration;
    };
    let fields: Vec<_> = body.split(", ").collect();
    if !fields.iter().all(|field| {
        field.split_once(": ").is_some_and(|(name, ty)| {
            name.trim_end_matches('?')
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                && ty
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_<>[] |&".contains(&b))
        })
    }) {
        return declaration;
    }
    format!("{head} = {{\n  {},\n}};", fields.join(",\n  "))
}

fn wrap_unions(declaration: String) -> String {
    if declaration.len() <= 96 || declaration.contains('\n') {
        return declaration;
    }
    let mut start = 0;
    let mut quote = None;
    let mut escaped = false;
    let mut output = String::new();
    for (index, ch) in declaration.char_indices() {
        match quote {
            Some(_) if escaped => escaped = false,
            Some(_) if ch == '\\' => escaped = true,
            Some(delimiter) if ch == delimiter => quote = None,
            None if matches!(ch, '"' | '\'' | '`') => quote = Some(ch),
            None if ch == '|' && declaration[index..].starts_with("| ") => {
                output.push_str(declaration[start..index].trim_end());
                output.push_str("\n  ");
                start = index;
            }
            _ => {}
        }
    }
    output.push_str(&declaration[start..]);
    output
}

fn list_json_help() -> String {
    format!(
        "JSON Output (default)\n\
         Use --output table for a human-readable view.\n\
         Pass next_cursor to --cursor with the same filters. null means no next page.\n\n\
         {}",
        json_types::<IssuePage>(None),
    )
}

fn claim_json_help() -> String {
    format!(
        "JSON Input (CANDIDATE)\n\
         Pass one item from issue queue unchanged.\n\n\
         {}\n\n\
         JSON Output\n\
         The claim UUID is a JSON string.\n\n\
         {}",
        json_types::<Candidate>(None),
        json_types::<Uuid>(Some("ClaimId")),
    )
}

fn owner_show_help(command: Command) -> Command {
    let config = json_config();
    let mut types = Definitions::new(&config);
    types.visit::<OwnerIssueDetail>();
    types.visit::<IssueRunHistory>();
    with_json_help(
        command,
        format!(
            "JSON Output\nWithout --run, returns OwnerIssueDetail.\nWith --run, returns IssueRunHistory for a run that claimed this issue.\n\n{}",
            types.take(),
        ),
    )
}

fn issue_output_help(command: Command, kind: Kind) -> Command {
    use Kind::{Integration, Owner, Run};

    match (command.get_name(), kind) {
        ("label", Owner | Integration) => command.mut_subcommands(|verb| {
            if kind == Integration && matches!(verb.get_name(), "add" | "remove") {
                typed_help::<crate::issue_labels::LabelChangeReceipt>(verb, "JSON Output", None)
            } else {
                typed_help::<crate::issue_labels::Labels>(verb, "JSON Output", None)
            }
        }),
        ("create", Owner | Run | Integration) => typed_help::<Created>(command, "JSON Output", None),
        ("comment", Owner | Run | Integration) => typed_help::<CommentReceipt>(command, "JSON Output", None),
        ("comments", Owner) => typed_help::<CommentPage>(
            command,
            "JSON Output\nPass next_after to --after when it is not null.",
            None,
        ),
        ("comment-edit", Owner) => typed_help::<CommentEditReceipt>(command, "JSON Output", None),
        ("comment-history", Owner | Integration) => typed_help::<CommentHistory>(
            command,
            "JSON Output\nPass next_after to --after when it is not null.",
            None,
        ),
        ("comments", Run) => typed_help::<AgentCommentPage>(
            command,
            "JSON Output\nPass next_after to --after when it is not null.",
            None,
        ),
        ("actions", Owner) => typed_help::<ExternalWorkflow>(
            command,
            "JSON Output\nUse issue transition to take an available action. Pass --evidence-version once per gate, in order.",
            None,
        ),
        ("actions", Integration) => typed_help::<shunt::protocol::QualifiedActorWorkflow>(
            command.mut_arg("issue", |arg| arg.help("Issue UUID, instance/project/number, or number with --project.")),
            "JSON Output\nWith an explicit project, pull_requests lists current PR URLs and version IDs authorized by the current entry or an available action.",
            None,
        ),
        ("actions", Run) => typed_help::<ClaimWorkflow>(
            command,
            "JSON Output",
            None,
        ),
        ("transition", Owner) => command.after_long_help(format!(
            "JSON Output\nUse a backlog activation action from issue actions.\n\n{}",
            json_types::<WorkflowView>(None),
        )),
        // Keep transition JSON help in long help only.
        ("transition", Run) => command.after_long_help(format!(
            "JSON Output\n\n{}",
            json_types::<ActionReceipt>(None),
        )),
        ("transition", Integration) => command
            .mut_arg("issue", |arg| arg.help("Issue UUID, instance/project/number, or number with --project."))
            .after_long_help(format!(
                "JSON Output\nThe transition response omits route_decision. Read it with issue actions.\n\n{}",
                json_types::<WorkflowView>(None),
            )),
        ("handoff", Run) => typed_help::<AgentHandoff>(
            command,
            "JSON Output\nhas_hidden_blocker appears when a blocker or its canonical issue\nis outside the run's project.",
            None,
        ),
        ("show", Integration) => typed_help::<crate::store::integration_reads::IntegrationIssueView>(
            command,
            "JSON Output\nA current route shows same-project relations. With read-issues, relations can span granted projects.",
            None,
        ),
        ("comments", Integration) => typed_help::<crate::server::IntegrationCommentPage>(
            command,
            "JSON Output\nPass next_after to --after when it is not null.",
            None,
        ),
        ("show", Owner) => owner_show_help(command),
        ("show", Run) => typed_help::<AgentIssueDetail>(
            command,
            "JSON Output\nThe state entry fields are null if the issue has no entry. Before claiming, inspect blocked_by and blocks for up to 32 direct links each in the run’s project. Other projects can affect effective_status.",
            None,
        ),
        ("queue", Integration) => typed_help::<shunt_api::routed::RoutedQueue>(
            command.about("List currently routed issues for the selected project and exit."),
            "JSON Output\nUse shunt --project INSTANCE/PROJECT issue queue. An empty queue has an empty issues array.",
            None,
        ),
        ("watch", Owner) => command.mut_arg("queue", |arg| arg.hide(true)).mut_arg("changes", |arg| arg.hide(true)).after_long_help(format!(
            "JSON Output\nOne object per line. Only issue frames are emitted; queue variants do not apply. A snapshot has a null issue when its state does not match. Save checkpoint.through for --after.\n\n{}",
            json_types::<WatchFrame<'static>>(None),
        )),
        ("watch", Integration) => command
            .mut_args(|arg| {
                let filtered = matches!(arg.get_id().as_str(), "state" | "kind" | "since" | "until" | "history_through");
                arg.hide(filtered)
            })
            .mut_arg("after", |arg| arg.help("Resume from an opaque checkpoint."))
            .mut_arg("snapshot", |arg| arg.help("Begin with the current routed work (default)."))
            .after_long_help(format!(
                "NDJSON Output\nEach stdout line is one frame. Select a project for --queue or a currently routed issue to follow. With --changes, follow changes to one issue or to all issues in the selected project. Save through for --after with the same mode and target.\n\n{}\n\n--changes:\n{}",
                json_types::<crate::workflow_watch::IntegrationWatchFrame>(None),
                json_types::<crate::workflow_watch::ChangesWatchFrame>(None),
            )),
        ("watch", Run) => command.mut_args(|arg| {
            let filtered = matches!(arg.get_id().as_str(), "queue" | "changes" | "state" | "kind" | "since" | "until" | "history_through");
            arg.hide(filtered)
        }),
        ("usage", Owner) => typed_help::<IssueUsage>(
            command,
            "JSON Output\nusage is null when no report was recorded. A recorded report includes\nmetrics and the raw reporter payload.",
            None,
        ),
        _ => command,
    }
}

fn for_kind(command: Command, kind: Kind) -> Command {
    use Kind::{Integration, Owner, Run, Runner};

    command
        .mut_arg("project", |arg| arg.hide(!matches!(kind, Owner | Integration)))
        .mut_arg("instance", |arg| arg.hide(!matches!(kind, Owner | Integration)))
        .mut_subcommands(|sub| {
            let visible = match sub.get_name() {
                "config" | "help" => true,
                "execute" => false,
                "mcp" => kind == Integration,
                "agent" | "usage" => matches!(kind, Owner | Integration),
                "run" => matches!(kind, Owner),
                "issue" => matches!(kind, Owner | Run | Integration),
                "workflow" | "routing" => matches!(kind, Owner | Integration),
                "project" => matches!(kind, Owner | Integration),
                "context" => matches!(kind, Owner | Integration),
                "journal" => matches!(kind, Owner | Integration | Run),
                "artifact" => matches!(kind, Owner | Run | Integration),
                "runner" => matches!(kind, Owner | Runner),
                _ => kind == Owner,
            };
            sub.hide(!visible)
        })
        .mut_subcommand("project", |project| {
            project.mut_subcommands(|verb| {
                let visible = kind == Owner
                    || (kind == Integration && matches!(verb.get_name(), "list" | "show"));
                verb.hide(!visible)
            })
        })
        .mut_subcommand("journal", |journal| {
            if kind != Run {
                return journal;
            }
            journal.about("Read or append to the live journal.").mut_subcommands(|verb| {
                match verb.get_name() {
                    "show" => verb.about("Read the live journal.")
                        .mut_arg("state", |arg| arg.hide(true).required(false))
                        .mut_arg("version", |arg| arg.hide(true))
                        .after_long_help(format!("JSON Output\n\n{}", json_types::<LiveJournal>(None))),
                    "append" => verb.mut_arg("state", |arg| arg.hide(true).required(false)),
                    _ => verb.hide(true),
                }
            })
        })
        .mut_subcommand("integration", |sub| {
            sub.mut_subcommand("list", |list| list.hide(kind != Owner))
                .mut_subcommand("key", |key| {
                key.hide(kind != Owner).mut_subcommands(|verb| verb.hide(kind != Owner))
            })
        })
        .mut_subcommand("runner", |sub| {
            let sub = if kind == Owner {
                sub.mut_arg("enabled_agents", |arg| arg.hide(true))
                    .mut_arg("config", |arg| arg.hide(true))
                    .mut_arg("command", |arg| arg.hide(true))
                    .override_usage("shunt runner <COMMAND>")
            } else {
                sub
            };
            sub.mut_subcommands(|verb| match (kind, verb.get_name()) {
                (Owner, "register") => typed_help::<crate::runner_registration::Registered>(
                    verb,
                    "JSON Output\nThe credential is only written to --key-file. Reuse that private file with the same name to retry.",
                    None,
                ),
                (Owner, "list") => typed_help::<Vec<crate::store::runner_registry::RunnerInfo>>(
                    verb,
                    "JSON Output",
                    None,
                ),
                (Owner, "rotate-key" | "revoke-key") => typed_help::<crate::runner_registration::KeyStatus>(
                    verb, "JSON Output", None,
                ),
                (_, "register" | "list" | "rotate-key" | "revoke-key") => verb.hide(true),
                (Owner, "activity") => typed_help::<crate::store::runner_activity::Page>(
                    verb,
                    "JSON Output\nUse next_cursor as --after to continue reading.",
                    None,
                ),
                (_, "activity") => verb.hide(true),
                (Owner, "show") => typed_help::<PickupStatus>(
                    verb,
                    "JSON Output\nRevision changes only when pickup changes. backoff_until is the active cooldown deadline in UTC Unix seconds, or null.",
                    None,
                ),
                (Owner, "pause" | "resume") => typed_help::<Pickup>(
                    verb,
                    "JSON Output\nRevision changes only when pickup changes.",
                    None,
                ),
                (_, "show" | "pause" | "resume") => verb.hide(true),
                _ => verb,
            })
        })
        .mut_subcommand("usage", |sub| {
            sub.mut_subcommands(|verb| match (kind, verb.get_name()) {
                (Integration, "export") => typed_help::<SharedUsagePage>(
                    verb, "JSON Output\nUse next_cursor with the same project and time window.", None,
                ),
                (Integration, "show") => typed_help::<SharedUsage>(verb, "JSON Output", None),
                (_, "show") => verb.hide(true),
                _ => verb,
            })
        })
        .mut_subcommand("agent", |sub| {
            sub.mut_subcommands(|verb| {
                let visible = kind == Owner
                    || (kind == Integration && matches!(verb.get_name(), "list" | "history"));
                let verb = verb.hide(!visible);
                match (kind, verb.get_name()) {
                    (Integration, "list") => typed_help::<SharedRunPage>(
                        verb.about("List runs in a project.").mut_arg("settled", |arg| arg.hide(true)),
                        "JSON Output\nUse next_cursor to continue the same project list.", None,
                    ),
                    (Integration, "history") => typed_help::<SharedRunDetail>(verb, "JSON Output", None),
                    (Owner, "history") => typed_help::<AgentHistory>(
                        verb,
                        "JSON Output\nRecorded settlement usage includes the raw reporter payload.",
                        None,
                    ),
                    (Owner, "list") => with_json_help(
                        verb.about("List occupied agent slots, or settled runs on your own runners."),
                        format!("JSON Output\nBy default: assigned runs, running runs, runs awaiting a verified stop, and profile cooldowns (retry_at is UTC Unix seconds).\n{}\nWith --settled: newest released slots first. Continue with --cursor.\n{}", json_types::<Vec<AgentListEntry>>(Some("ActiveAgentRuns")), json_types::<SettledAgentPage>(None)),
                    ),
                    _ => verb,
                }
            })
        })
        .mut_subcommand("artifact", |sub| {
            if kind == Integration {
                return sub.about("Read and attach artifacts on routed issues. Folder uploads need attach-artifacts. Off-route reads need read-artifacts.").mut_subcommands(|verb| {
                    let visible = matches!(verb.get_name(), "list" | "show" | "get" | "current" | "attach");
                    verb.hide(!visible)
                });
            }
            if kind == Run {
                sub.about("Read artifacts in the run’s project. Attach non-folder evidence with a live claim.").mut_subcommands(|verb| {
                    if verb.get_name() == "attach" {
                        verb.mut_arg("folder", |arg| arg.hide(true))
                            .mut_group("artifact_input", |group| {
                                // Hidden arguments still appear in required groups' usage.
                                let visible: Vec<_> = group
                                    .get_args()
                                    .filter(|id| id.as_str() != "folder")
                                    .cloned()
                                    .collect();
                                group.arg(clap::builder::Resettable::Reset).args(visible)
                            })
                    } else {
                        let visible = matches!(verb.get_name(), "list" | "show" | "get" | "current");
                        verb.hide(!visible)
                    }
                })
            } else {
                sub
            }
        })
        .mut_subcommand("issue", |sub| {
            sub.mut_subcommands(|verb| {
                let visible = match verb.get_name() {
                    "create" => matches!(kind, Owner | Run | Integration),
                    "comment" => matches!(kind, Owner | Run | Integration),
                    "list" | "show" | "comments" => matches!(kind, Owner | Run | Integration),
                    "label" | "comment-history" => matches!(kind, Owner | Integration),
                    "block" | "unblock" | "duplicate" | "parent" => matches!(kind, Owner | Run | Integration),
                    "park" | "resume" => matches!(kind, Owner | Integration),
                    "queue" => matches!(kind, Run | Integration),
                    "handoff" | "claim" => kind == Run,
                    "watch" => matches!(kind, Owner | Run | Integration),
                    "actions" => matches!(kind, Owner | Run | Integration),
                    "transition" => matches!(kind, Owner | Run | Integration),
                    "edit" | "move" | "approve" | "reject" => matches!(kind, Owner | Integration),
                    _ => kind == Owner,
                };
                verb.hide(!visible)
            })
            .mut_subcommand("create", |sub| {
                sub.mut_args(|arg| {
                    let hidden = match arg.get_id().as_str() {
                        "duplicate_of" => kind == Run,
                        "workflow_id" => kind != Owner,
                        _ => false,
                    };
                    arg.hide(hidden)
                })
            })
            .mut_subcommand("list", |sub| {
                sub.mut_arg("claimed", |arg| arg.hide(kind != Run))
                    .mut_arg("pending_proposals", |arg| arg.hide(kind != Owner))
            })
            .mut_subcommand("show", |sub| {
                sub.mut_arg("run", |arg| arg.hide(kind != Owner))
            })
            .mut_subcommand("label", |sub| {
                sub.mut_subcommands(|verb| {
                    verb.hide(!matches!(kind, Owner | Integration))
                })
            })
            .mut_subcommands(|sub| issue_output_help(sub, kind))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::issue_list::IssueSummary;
    use serde_json::{Value, json};

    fn check_fields(wire: Value, declaration: &str) {
        for (field, value) in wire.as_object().unwrap() {
            let ty = match value {
                Value::Number(_) => "number",
                Value::Null => "string | null",
                Value::String(_) => "string",
                _ => panic!("unexpected fixture field {field}"),
            };
            assert!(
                declaration.contains(&format!("{field}: {ty}")),
                "{field} in {declaration}"
            );
        }
    }

    #[test]
    fn workflow_view_serializes_optional_fields_with_the_documented_presence() {
        use shunt::{
            artifact_gate::{GateCheck, GateStatus},
            protocol::{HandoffBlocker, WorkflowEntry},
            workflow::{StateEntry, WorkflowStateId},
            workflow_graph::{ArtifactKind, ArtifactRequirement},
        };

        let issue_id = Uuid::new_v4();
        let mut view = WorkflowView {
            issue_id,
            version: 7,
            workflow_revision: 2,
            entry: WorkflowEntry::Absent {},
            available_actions: vec![],
            artifact_gates: Default::default(),
            effective_blockers: vec![],
            status: Some("quarantined".into()),
        };
        assert_eq!(
            serde_json::to_value(&view).unwrap(),
            json!({
                "issue_id": issue_id, "version": 7, "workflow_revision": 2,
                "available_actions": [], "status": "quarantined",
            })
        );

        view.entry = WorkflowEntry::Present(StateEntry {
            state: WorkflowStateId::IMPLEMENT,
            entry_version: 6,
        });
        view.status = None;
        view.available_actions = vec!["complete".into()];
        let proof = Uuid::new_v4();
        view.artifact_gates.insert(
            "complete".into(),
            vec![GateCheck {
                requirement: ArtifactRequirement {
                    name: "proof".into(),
                    kind: Some(ArtifactKind::File),
                    content_type_prefix: None,
                },
                current_kind: Some(ArtifactKind::File),
                status: GateStatus::Satisfied { version_id: proof },
            }],
        );
        let blocked = Uuid::new_v4().to_string();
        view.effective_blockers.push(HandoffBlocker {
            issue_id: blocked.clone(),
            canonical_issue_id: blocked.clone(),
        });
        assert_eq!(
            serde_json::to_value(&view).unwrap(),
            json!({
                "issue_id": issue_id, "version": 7, "workflow_revision": 2,
                "workflow_state": WorkflowStateId::IMPLEMENT, "state_entry_version": 6,
                "available_actions": ["complete"],
                "artifact_gates": {"complete": [{
                    "requirement": {"name": "proof", "kind": "file"},
                    "current_kind": "file", "status": "satisfied", "version_id": proof,
                }]},
                "effective_blockers": [{"issue_id": blocked, "canonical_issue_id": blocked}],
            })
        );
    }

    #[test]
    fn json_help_uses_the_wire_names_numeric_types_and_required_nullable_fields() {
        let id = Uuid::new_v4();
        let candidate = Candidate {
            issue: id,
            number: i64::MAX,
            version: 17,
            title: None,
        };
        let input = serde_json::to_value(&candidate).unwrap();
        let round_trip: Candidate = serde_json::from_value(input.clone()).unwrap();
        assert_eq!(round_trip.number, i64::MAX);
        let claim = claim_json_help();
        check_fields(input, &claim);
        assert!(!claim.contains("entry:") && !claim.contains("decision:"));
        assert_eq!(serde_json::to_value(id).unwrap(), json!(id.to_string()));
        assert!(claim.contains("type ClaimId = string;"));

        let page = IssuePage {
            items: vec![IssueSummary {
                issue_id: id.to_string(),
                number: i64::MAX,
                title: "fixture".into(),
                version: 17,
                workflow_id: id.to_string(),
                workflow_name: Some("Starter".into()),
                workflow_state_name: None,
                workflow_state_kind: None,
                effective_status: Some(shunt_api::issues::IssueStatus::Quarantined),
                workflow_revision: 2,
                workflow_state: None,
            }],
            next_cursor: None,
        };
        let wire = serde_json::to_value(&page).unwrap();
        let list = list_json_help();
        assert!(wire["next_cursor"].is_null());
        assert!(list.contains("next_cursor: string | null"));
        assert!(list.contains("items: Array<IssueSummary>"));
        let mut item = wire["items"][0].clone();
        assert_eq!(
            item.as_object_mut().unwrap().remove("effective_status"),
            Some(json!("quarantined"))
        );
        assert!(list.contains("effective_status: IssueStatus | null"));
        assert!(list.contains("type IssueStatus = \"quarantined\""));
        check_fields(item, &list);
        assert!(!list.contains("bigint"));
    }

    fn render_help(mut cmd: Command, path: &[&str], long: bool) -> String {
        let mut current = &mut cmd;
        for &name in path {
            current = current
                .find_subcommand_mut(name)
                .unwrap_or_else(|| panic!("missing subcommand {name} in {path:?}"));
        }
        if long {
            current.render_long_help().to_string()
        } else {
            current.render_help().to_string()
        }
    }

    #[test]
    fn help_tree_omits_env_prose_and_keeps_json_sections_in_long_help() {
        use clap::CommandFactory;

        fn walk(cmd: &mut Command, trail: &mut Vec<String>) {
            let short = cmd.render_help().to_string();
            let long = cmd.render_long_help().to_string();
            assert!(
                !short.contains("JSON Output") && !short.contains("JSON Input"),
                "short help leaked JSON section for {trail:?}:\n{short}"
            );
            for (label, text) in [("short", &short), ("long", &long)] {
                let lower = text.to_ascii_lowercase();
                for forbidden in ["shunt_", "owner key", "run key", "direct-user key"] {
                    assert!(
                        !lower.contains(forbidden),
                        "{label} help for {trail:?} leaked {forbidden:?}:\n{text}"
                    );
                }
            }
            let names: Vec<String> = cmd
                .get_subcommands()
                .filter(|s| s.get_name() != "help")
                .map(|s| s.get_name().to_owned())
                .collect();
            for name in names {
                trail.push(name.clone());
                walk(cmd.find_subcommand_mut(&name).unwrap(), trail);
                trail.pop();
            }
        }

        let mut base = enrich(crate::Cli::command());
        walk(&mut base, &mut vec!["shunt".into()]);
        for kind in [Kind::Owner, Kind::Integration, Kind::Run, Kind::Runner] {
            let mut contextual = for_kind(enrich(crate::Cli::command()), kind);
            walk(&mut contextual, &mut vec![format!("shunt({kind:?})")]);
        }
    }

    #[test]
    fn contextual_help_visibility_matches_key_kind() {
        use clap::CommandFactory;

        let visible_subs = |kind: Kind, path: &[&str]| -> Vec<String> {
            let cmd = for_kind(enrich(crate::Cli::command()), kind);
            let mut current = &cmd;
            for &name in path {
                current = current.find_subcommand(name).unwrap();
            }
            current
                .get_subcommands()
                .filter(|s| !s.is_hide_set() && s.get_name() != "help")
                .map(|s| s.get_name().to_owned())
                .collect()
        };

        // Top-level visibility per key kind.
        let run_top = visible_subs(Kind::Run, &[]);
        assert!(run_top.contains(&"issue".into()) && run_top.contains(&"journal".into()));
        assert!(!run_top.contains(&"project".into()) && !run_top.contains(&"runner".into()));
        assert!(!run_top.contains(&"execute".into()));

        let runner_top = visible_subs(Kind::Runner, &[]);
        assert_eq!(runner_top, vec!["config", "runner"]);

        let integration_top = visible_subs(Kind::Integration, &[]);
        assert!(
            integration_top.contains(&"project".into())
                && integration_top.contains(&"agent".into())
        );
        assert!(
            !integration_top.contains(&"runner".into())
                && !integration_top.contains(&"member".into())
        );

        // Nested subcommand visibility.
        let run_issue = visible_subs(Kind::Run, &["issue"]);
        assert!(
            run_issue.contains(&"queue".into())
                && run_issue.contains(&"claim".into())
                && run_issue.contains(&"handoff".into())
        );
        assert!(
            !run_issue.contains(&"edit".into())
                && !run_issue.contains(&"move".into())
                && !run_issue.contains(&"approve".into())
        );

        assert!(visible_subs(Kind::Integration, &["issue"]).contains(&"queue".into()));

        let owner_issue = visible_subs(Kind::Owner, &["issue"]);
        assert!(
            owner_issue.contains(&"edit".into())
                && owner_issue.contains(&"move".into())
                && owner_issue.contains(&"approve".into())
        );
        assert!(
            !owner_issue.contains(&"queue".into())
                && !owner_issue.contains(&"claim".into())
                && !owner_issue.contains(&"handoff".into())
        );

        assert_eq!(
            visible_subs(Kind::Run, &["journal"]),
            vec!["show", "append"]
        );
        assert_eq!(
            visible_subs(Kind::Run, &["artifact"]),
            vec!["list", "show", "attach", "current", "get"]
        );
        assert_eq!(
            visible_subs(Kind::Integration, &["project"]),
            vec!["list", "show"]
        );
        assert_eq!(
            visible_subs(Kind::Integration, &["agent"]),
            vec!["list", "history"]
        );
        assert_eq!(
            visible_subs(Kind::Integration, &["integration"]),
            vec!["grant"]
        );
        assert!(visible_subs(Kind::Runner, &["runner"]).is_empty());
        assert!(!visible_subs(Kind::Owner, &["runner"]).is_empty());

        // Key-scoped flags.
        let run_attach = render_help(
            for_kind(enrich(crate::Cli::command()), Kind::Run),
            &["artifact", "attach"],
            true,
        );
        assert!(!run_attach.contains("--folder"));
        let owner_runner = render_help(
            for_kind(enrich(crate::Cli::command()), Kind::Owner),
            &["runner"],
            true,
        );
        assert!(!owner_runner.contains("--config") && !owner_runner.contains("--enable-agent"));
    }

    #[test]
    fn contextual_long_help_selects_key_appropriate_json_types() {
        use clap::CommandFactory;

        for (kind, path, expected, forbidden) in [
            (
                Kind::Owner,
                &["issue", "show"][..],
                "OwnerIssueDetail",
                Some("AgentIssueDetail"),
            ),
            (
                Kind::Run,
                &["issue", "show"],
                "AgentIssueDetail",
                Some("OwnerIssueDetail"),
            ),
            (
                Kind::Owner,
                &["issue", "actions"],
                "ExternalWorkflow",
                Some("ClaimWorkflow"),
            ),
            (
                Kind::Run,
                &["issue", "actions"],
                "ClaimWorkflow",
                Some("ExternalWorkflow"),
            ),
            (
                Kind::Integration,
                &["issue", "actions"],
                "QualifiedActorWorkflow",
                Some("ClaimWorkflow"),
            ),
            (
                Kind::Owner,
                &["issue", "comments"],
                "type CommentPage =",
                Some("AgentCommentPage"),
            ),
            (
                Kind::Run,
                &["issue", "comments"],
                "type AgentCommentPage =",
                Some("type CommentPage ="),
            ),
            (
                Kind::Owner,
                &["agent", "list"],
                "ActiveAgentRuns",
                Some("SharedRunPage"),
            ),
            (
                Kind::Integration,
                &["agent", "list"],
                "SharedRunPage",
                Some("ActiveAgentRuns"),
            ),
            (
                Kind::Owner,
                &["agent", "history"],
                "AgentHistory",
                Some("SharedRunDetail"),
            ),
            (
                Kind::Integration,
                &["agent", "history"],
                "SharedRunDetail",
                Some("AgentHistory"),
            ),
            (
                Kind::Owner,
                &["usage", "export"],
                "type UsagePage =",
                Some("SharedUsagePage"),
            ),
            (
                Kind::Integration,
                &["usage", "export"],
                "type SharedUsagePage =",
                Some("type UsagePage ="),
            ),
            (
                Kind::Run,
                &["journal", "show"],
                "LiveJournal",
                Some("JournalVersionRecord"),
            ),
            (
                Kind::Owner,
                &["journal", "show"],
                "JournalVersionRecord",
                None,
            ),
        ] {
            let cmd = for_kind(enrich(crate::Cli::command()), kind);
            let long = render_help(cmd, path, true);
            assert!(
                long.contains(expected),
                "{kind:?} {path:?} missing {expected}:\n{long}"
            );
            if let Some(absent) = forbidden {
                assert!(
                    !long.contains(absent),
                    "{kind:?} {path:?} unexpectedly contained {absent}:\n{long}"
                );
            }
        }
    }
}
