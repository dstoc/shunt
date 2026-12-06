//! Evaluate the owner-authorized destination rule.
use super::{ACTIVE, INPUT_MAX, OUTPUT_MAX, SOURCE_MAX, Slot};
use regorus::{Engine, Value};

/// The pickup destination. An agent belongs to the input's project and state.
#[derive(Debug, Eq, PartialEq)]
pub enum Destination {
    Agent,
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
        ("agent", 1) => Destination::Agent,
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
}
