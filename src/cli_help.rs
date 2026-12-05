use clap::Command;
use clap::error::ErrorKind;

use crate::api_key::Kind;

pub(crate) fn matches(command: Command) -> clap::ArgMatches {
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

fn for_kind(mut command: Command, kind: Kind) -> Command {
    use Kind::{Integration, Owner, Run, Runner};

    command = command
        .mut_arg("project", |arg| arg.hide(kind != Owner))
        .mut_subcommands(|sub| {
            let visible = match sub.get_name() {
                "backup" | "config" | "help" => true,
                "agent" => kind == Owner,
                "issue" => matches!(kind, Owner | Run | Integration),
                "workflow" => matches!(kind, Owner | Integration),
                "runner" => kind == Runner,
                _ => kind == Owner,
            };
            sub.hide(!visible)
        })
        .mut_subcommand("agent", |sub| {
            sub.mut_subcommands(|verb| verb.hide(kind != Owner))
        })
        .mut_subcommand("workflow", |sub| {
            sub.mut_subcommands(|verb| {
                let visible = match verb.get_name() {
                    "definition" => kind == Owner,
                    _ => kind == Integration,
                };
                verb.hide(!visible)
            })
        })
        .mut_subcommand("issue", |sub| {
            sub.mut_subcommands(|verb| {
                let visible = match verb.get_name() {
                    "create" | "list" | "show" | "comments" | "comment" | "block" | "unblock"
                    | "duplicate" => {
                        matches!(kind, Owner | Run)
                    }
                    "handoff" | "queue" | "claim" => kind == Run,
                    "actions" => matches!(kind, Owner | Run | Integration),
                    "transition" => matches!(kind, Run | Integration),
                    _ => kind == Owner,
                };
                verb.hide(!visible)
            })
            .mut_subcommand("create", |sub| {
                sub.mut_args(|arg| {
                    let hidden = match arg.get_id().as_str() {
                        "parent" | "base_version" | "requested_state" | "blocks_parent" => {
                            kind != Run
                        }
                        "workflow_revision" | "blocked_by" | "blocks" | "duplicate_of" => {
                            kind == Run
                        }
                        _ => false,
                    };
                    arg.hide(hidden)
                })
            })
            .mut_subcommand("show", |sub| {
                sub.mut_arg("run", |arg| arg.hide(kind == Run))
            })
        });

    if kind == Owner {
        for verb in ["block", "unblock"] {
            command = command.mut_subcommand("issue", |sub| {
                sub.mut_subcommand(verb, |action| {
                    action
                        .mut_arg("run_id", |arg| arg.hide(true))
                        .mut_arg("execution_id", |arg| arg.hide(true))
                        .mut_arg("claim_id", |arg| arg.hide(true))
                })
            });
        }
    }
    command
}
