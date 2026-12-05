use clap::error::ErrorKind;
use clap::{Arg, ArgAction, Command};
use ts_rs::{Config, TS};
use uuid::Uuid;

use crate::{
    api_key::Kind,
    issue_list::{IssuePage, IssueSummary},
    store::agent_work::Candidate,
};

pub(crate) fn matches(command: Command) -> clap::ArgMatches {
    let command = command.mut_subcommand("issue", |issue| {
        issue
            .mut_subcommand("list", |list| with_json_help(list, list_json_help()))
            .mut_subcommand("claim", |claim| with_json_help(claim, claim_json_help()))
    });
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

fn with_json_help(command: Command, help: String) -> Command {
    // Adding long help would otherwise change Clap's existing short-help hint.
    command
        .disable_help_flag(true)
        .arg(
            Arg::new("help")
                .short('h')
                .long("help")
                .action(ArgAction::Help)
                .help("Print help"),
        )
        .after_long_help(help)
}

fn json_config() -> Config {
    // Serde emits i64 and u64 as JSON numbers. TS's default is bigint.
    Config::new().with_large_int("number")
}

fn list_json_help() -> String {
    let config = json_config();
    format!(
        "JSON Output (--json)\n\
         The default output is a table. Owner and run keys use the same JSON shape.\n\
         Pass next_cursor to --cursor with the same filters. null means no next page.\n\n\
         {}\n{}",
        IssuePage::decl(&config),
        IssueSummary::decl(&config),
    )
}

fn claim_json_help() -> String {
    let config = json_config();
    format!(
        "JSON Input (--candidate)\n\
         Pass one JSON object returned by issue queue for this execution.\n\n\
         {}\n\n\
         JSON Output\n\
         The claim UUID is a JSON string.\n\n\
         type ClaimId = {};",
        Candidate::decl(&config),
        Uuid::inline(&config),
    )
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

#[cfg(test)]
mod tests {
    use super::*;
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
    fn json_help_uses_the_wire_names_numeric_types_and_required_nullable_fields() {
        let id = Uuid::new_v4();
        let candidate = Candidate {
            issue: id,
            number: i64::MAX,
            version: 17,
        };
        let input = serde_json::to_value(&candidate).unwrap();
        let round_trip: Candidate = serde_json::from_value(input.clone()).unwrap();
        assert_eq!(round_trip.number, i64::MAX);
        let claim = claim_json_help();
        check_fields(input, &claim);
        assert_eq!(serde_json::to_value(id).unwrap(), json!(id.to_string()));
        assert!(claim.contains("type ClaimId = string;"));

        let page = IssuePage {
            items: vec![IssueSummary {
                issue_id: id.to_string(),
                number: i64::MAX,
                task: "fixture".into(),
                version: 17,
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
        check_fields(wire["items"][0].clone(), &list);
        assert!(!list.contains("bigint"));
    }
}
