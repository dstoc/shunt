//! Evaluate the owner-authorized destination rule.
use super::{ACTIVE, Choice, INPUT_MAX, OUTPUT_MAX, SOURCE_MAX, Slot};
use regorus::{Engine, Value};

/// The pickup destination. An agent belongs to the input's project and state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Destination {
    Agent { pairs: Vec<Choice> },
    ExternalActor { actor: String },
    User { user_id: String },
    AnyUser,
    AnyActor,
}

/// Outcomes with no usable destination.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DestinationError {
    Undefined,
    Conflicting,
    Invalid,
    EvaluationFailed,
    Busy,
}

/// Parse an owner-supplied program before activating its revision.
pub fn validate_destination(source: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        source.len() <= SOURCE_MAX,
        "routing source exceeds the limit"
    );
    Engine::new().add_policy("destination.rego".into(), source.into())?;
    Ok(())
}

/// Evaluate the complete destination rule against a caller-supplied snapshot.
/// The caller owns the snapshot's consistency, revisions, and publication.
pub fn evaluate_destination(
    source: &str,
    input_json: &[u8],
) -> Result<Destination, DestinationError> {
    use DestinationError::*;
    if source.len() > SOURCE_MAX || input_json.len() > INPUT_MAX {
        return Err(EvaluationFailed);
    }
    let _slot = Slot::acquire(&ACTIVE).map_err(|_| Busy)?;
    let input = std::str::from_utf8(input_json).map_err(|_| EvaluationFailed)?;
    let mut engine = Engine::new();
    engine
        .add_policy("destination.rego".into(), source.into())
        .map_err(|_| EvaluationFailed)?;
    engine.set_input(Value::from_json_str(input).map_err(|_| EvaluationFailed)?);

    // Bind the term so a defined boolean false is an invalid result, not undefined.
    let query = "destination := data.shunt.routing.destination";
    let results = engine
        .eval_query(query.into(), false)
        .map_err(evaluation_error)?;
    let value = match results.result.as_slice() {
        [] => return Err(Undefined),
        [row] => &row.bindings["destination"],
        _ => return Err(Conflicting),
    };
    parse_destination(value).ok_or(Invalid)
}

fn evaluation_error(error: anyhow::Error) -> DestinationError {
    // Regorus 0.15 reports these interpreter conflicts as untyped diagnostics.
    // Inspect only the diagnostic line. Do not return source or input details.
    let diagnostic = error.to_string();
    let message = diagnostic.lines().last().unwrap_or_default();
    if message.starts_with("error: rule conflicts with rule at ")
        || message == "error: complete rules should not produce multiple outputs"
    {
        DestinationError::Conflicting
    } else {
        DestinationError::EvaluationFailed
    }
}

/// The actor slug is the same exact identifier used by credential registration.
pub fn valid_actor_name(actor: &str) -> bool {
    !actor.is_empty()
        && actor.len() <= 64
        && actor
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

fn pair_parts(item: &Value) -> Option<(&str, &str)> {
    if item.as_object().ok()?.len() != 2 {
        return None;
    }
    let (Value::String(model), Value::String(effort)) = (&item["model"], &item["effort"]) else {
        return None;
    };
    Some((model, effort))
}

fn parse_pairs(destination: &Value) -> Option<Vec<Choice>> {
    let items = destination["pairs"].as_array().ok()?;
    if items.is_empty() {
        return None;
    }
    // Bound temporary JSON before serialization, even for a much larger result.
    const MIN_PAIR_BYTES: usize = r#"{"model":"","effort":""}"#.len();
    let mut remaining = OUTPUT_MAX.checked_sub(items.len().checked_mul(MIN_PAIR_BYTES)?)?;
    for item in items {
        let (model, effort) = pair_parts(item)?;
        remaining = remaining
            .checked_sub(model.len())?
            .checked_sub(effort.len())?;
        if model.trim().is_empty() || effort.trim().is_empty() {
            return None;
        }
    }
    if destination.to_json_str().ok()?.len() > OUTPUT_MAX {
        return None;
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut pairs = Vec::new();
    for item in items {
        let (model, effort) = pair_parts(item)?;
        if seen.insert((model, effort)) {
            pairs.push(Choice {
                model: model.to_owned(),
                effort: effort.to_owned(),
            });
        }
    }
    Some(pairs)
}

fn parse_destination(value: &Value) -> Option<Destination> {
    let fields = value.as_object().ok()?;
    let Value::String(kind) = &value["kind"] else {
        return None;
    };
    let identifier = |field: &str| match &value[field] {
        Value::String(text) if text.len() <= OUTPUT_MAX && !text.trim().is_empty() => {
            Some(text.to_string())
        }
        _ => None,
    };
    let destination = match (kind.as_ref(), fields.len()) {
        ("agent", 2) => {
            return Some(Destination::Agent {
                pairs: parse_pairs(value)?,
            });
        }
        ("external_actor", 2) => Destination::ExternalActor {
            actor: identifier("actor").filter(|name| valid_actor_name(name))?,
        },
        ("user", 2) => Destination::User {
            user_id: identifier("user_id")?,
        },
        ("any_user", 1) => Destination::AnyUser,
        ("any_actor", 1) => Destination::AnyActor,
        _ => return None,
    };
    (value.to_json_str().ok()?.len() <= OUTPUT_MAX).then_some(destination)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_actor_cannot_use_the_wildcard_queue_marker() {
        for actor in ["*", "CI", "two words", "a/b"] {
            let source = format!(
                r#"package shunt.routing
destination := {{"kind":"external_actor","actor":"{actor}"}}"#
            );
            assert_eq!(
                evaluate_destination(&source, b"{}"),
                Err(DestinationError::Invalid)
            );
        }
        let source = r#"package shunt.routing
destination := {"kind":"any_actor"}"#;
        assert_eq!(
            evaluate_destination(source, b"{}"),
            Ok(Destination::AnyActor)
        );
    }

    #[test]
    fn oversized_repeated_pairs_do_not_shrink_past_the_output_limit() {
        let pair = r#"{"model":"sol","effort":"medium"}"#;
        let raw = format!(
            r#"{{"kind":"agent","pairs":[{}]}}"#,
            vec![pair; OUTPUT_MAX / pair.len() + 1].join(",")
        );
        assert_eq!(
            parse_destination(&Value::from_json_str(&raw).unwrap()),
            None
        );
    }

    #[test]
    fn agent_destination_requires_nonempty_ordered_pairs_and_deduplicates() {
        let source = r#"package shunt.routing
destination := {
    "kind": "agent",
    "pairs": [
        {"model": "sol", "effort": "medium"},
        {"model": "astra", "effort": "high"},
        {"model": "sol", "effort": "medium"}
    ]
}"#;
        assert_eq!(
            evaluate_destination(source, b"{}"),
            Ok(Destination::Agent {
                pairs: vec![
                    Choice {
                        model: "sol".into(),
                        effort: "medium".into()
                    },
                    Choice {
                        model: "astra".into(),
                        effort: "high".into()
                    },
                ]
            })
        );
        for invalid in [
            r#"{"kind":"agent"}"#,
            r#"{"kind":"agent","pairs":[]}"#,
            r#"{"kind":"agent","pairs":{{"model":"sol","effort":"medium"}}}"#,
            r#"{"kind":"agent","pairs":[{"model":"sol"}]}"#,
            r#"{"kind":"agent","pairs":[{"effort":"medium"}]}"#,
            r#"{"kind":"agent","pairs":[{"model":" ","effort":"medium"}]}"#,
            r#"{"kind":"agent","pairs":[{"model":"sol","effort":""}]}"#,
            r#"{"kind":"agent","pairs":[{"model":"sol","effort":"medium","extra":1}]}"#,
            r#"{"kind":"agent","pairs":[{"model":1,"effort":"medium"}]}"#,
            r#"{"kind":"agent","pairs":"sol/medium"}"#,
            r#"{"kind":"agent","pairs":[{"model":"sol","effort":"medium"}],"extra":true}"#,
        ] {
            let source = format!("package shunt.routing\ndestination := {invalid}");
            assert_eq!(
                evaluate_destination(&source, b"{}"),
                Err(DestinationError::Invalid),
                "{invalid}"
            );
        }
    }
}
