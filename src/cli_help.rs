use std::{any::TypeId, collections::HashSet};

use clap::error::ErrorKind;
use clap::{Arg, ArgAction, Command};
use ts_rs::{Config, TS, TypeVisitor};
use uuid::Uuid;

use crate::{
    api_key::Kind, artifacts::VersionPage, backup::Report, issue_list::IssuePage,
    store::agent_work::Candidate,
};

pub(crate) fn matches(command: Command) -> clap::ArgMatches {
    let command = command
        .mut_subcommand("issue", |issue| {
            issue
                .mut_subcommand("list", |list| with_json_help(list, list_json_help()))
                .mut_subcommand("claim", |claim| with_json_help(claim, claim_json_help()))
                .mut_subcommand("queue", |queue| {
                    with_json_help(
                        queue,
                        format!(
                            "JSON Output\nUse a run key. Pass one candidate to issue claim --candidate.\n\n{}",
                            json_types::<Vec<Candidate>>(Some("IssueQueue")),
                        ),
                    )
                })
        })
        .mut_subcommand("artifact", |artifact| {
            artifact.mut_subcommand("show", |show| {
                with_json_help(
                    show,
                    format!(
                        "JSON Output (--json)\nThe default output is a table.\nA null next_before means there are no older versions.\n\n{}",
                        json_types::<VersionPage>(None),
                    ),
                )
            })
        })
        .mut_subcommand("backup", |backup| {
            backup.mut_subcommands(|sub| {
                if !matches!(sub.get_name(), "create" | "verify" | "restore") {
                    return sub;
                }
                let hint = if sub.get_name() == "restore" {
                    "A successful restore includes restore information."
                } else {
                    "This command omits the restore field."
                };
                with_json_help(
                    sub,
                    format!("JSON Output\n{hint}\n\n{}", json_types::<Report>(None)),
                )
            })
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
        .next_display_order(None)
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

fn json_types<T: TS + 'static>(alias: Option<&str>) -> String {
    struct Definitions<'a> {
        config: &'a Config,
        seen: HashSet<TypeId>,
        declarations: Vec<String>,
    }

    impl TypeVisitor for Definitions<'_> {
        fn visit<T: TS + 'static + ?Sized>(&mut self) {
            if T::output_path().is_some() && self.seen.insert(TypeId::of::<T>()) {
                self.declarations.push(format_record(T::decl(self.config)));
                T::visit_dependencies(self);
            }
        }
    }

    let config = json_config();
    let mut types = Definitions {
        config: &config,
        seen: HashSet::new(),
        declarations: Vec::new(),
    };
    if let Some(alias) = alias {
        types
            .declarations
            .push(format!("type {alias} = {};", T::name(&config)));
        T::visit_generics(&mut types);
        T::visit_dependencies(&mut types);
    } else {
        types.visit::<T>();
    }
    types.declarations.join("\n\n")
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

fn list_json_help() -> String {
    format!(
        "JSON Output (--json)\n\
         The default output is a table. Owner and run keys use the same JSON shape.\n\
         Pass next_cursor to --cursor with the same filters. null means no next page.\n\n\
         {}",
        json_types::<IssuePage>(None),
    )
}

fn claim_json_help() -> String {
    format!(
        "JSON Input (--candidate)\n\
         Pass one item from issue queue unchanged.\n\n\
         {}\n\n\
         JSON Output\n\
         The claim UUID is a JSON string.\n\n\
         {}",
        json_types::<Candidate>(None),
        json_types::<Uuid>(Some("ClaimId")),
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
