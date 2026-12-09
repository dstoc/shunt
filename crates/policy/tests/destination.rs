use serde_json::json;
use shunt_policy::{Choice, Destination, DestinationError, evaluate_destination};

#[test]
fn proposal_sample_routes_issues_in_the_same_state_differently() {
    let source = include_str!("../../../docs/proposal.md")
        .split_once("#### Rego example\n")
        .unwrap()
        .1
        .split_once("```rego\n")
        .unwrap()
        .1
        .split_once("```")
        .unwrap()
        .0;
    let evaluate = |project, state, labels| {
        let snapshot = json!({
            "project": {"id": project},
            "workflow": {"id": "workflow-shunt"},
            "state": {"id": state},
            "issue": {"labels": labels, "metadata": {}}
        });
        evaluate_destination(source, &serde_json::to_vec(&snapshot).unwrap())
    };
    assert_eq!(
        evaluate("project-shunt", "state-implement", vec![]),
        Ok(Destination::Agent {
            pairs: vec![
                Choice {
                    model: "astra".into(),
                    effort: "high".into(),
                },
                Choice {
                    model: "sol".into(),
                    effort: "medium".into(),
                },
            ],
        })
    );
    assert_eq!(
        evaluate("project-shunt", "state-check", vec!["manual-check"]),
        Ok(Destination::AnyUser)
    );
    assert_eq!(
        evaluate("project-shunt", "state-check", vec![]),
        Ok(Destination::ExternalActor { actor: "ci".into() })
    );
    assert_eq!(
        evaluate("project-other", "state-check", vec![]),
        Err(DestinationError::Undefined)
    );
}

#[test]
fn destination_contract_distinguishes_outcomes() {
    use DestinationError::*;
    let evaluate = |rules: &str| {
        evaluate_destination(&format!("package shunt.routing\n{rules}"), br#"{"x": 0}"#)
    };
    let agent = r#"{"kind":"agent","pairs":[{"model":"astra","effort":"high"}]}"#;
    let agent_dest = Destination::Agent {
        pairs: vec![Choice {
            model: "astra".into(),
            effort: "high".into(),
        }],
    };
    assert_eq!(evaluate("helper := true"), Err(Undefined));
    assert_eq!(
        evaluate(&format!("destination := {agent} if input.x > 0")),
        Err(Undefined)
    );
    assert_eq!(
        evaluate(&format!(
            "destination := {agent}\ndestination := {{\"kind\":\"any_actor\"}}"
        )),
        Err(Conflicting)
    );
    assert_eq!(
        evaluate(&format!("destination := {agent}\ndestination := {agent}")),
        Ok(agent_dest)
    );
    assert_eq!(
        evaluate("destination := {\"kind\":\"any_actor\"}"),
        Ok(Destination::AnyActor)
    );
    assert_eq!(
        evaluate("destination := {\"kind\":\"user\", \"user_id\": \"user-5\"}"),
        Ok(Destination::User {
            user_id: "user-5".into()
        })
    );
    assert_eq!(
        evaluate("destination := 1 / input.x"),
        Err(EvaluationFailed)
    );
    assert_eq!(evaluate("destination := {"), Err(EvaluationFailed));
    for result in [
        "false",
        "null",
        "[]",
        "{}",
        r#"{"kind":"model"}"#,
        r#"{"kind":"agent"}"#,
        r#"{"kind":"agent","pairs":[]}"#,
        r#"{"kind":"agent","pairs":[{"model":"astra","effort":"high"}],"project":"elsewhere"}"#,
        r#"{"kind":"external_actor"}"#,
        r#"{"kind":"external_actor","actor":" "}"#,
        r#"{"kind":"external_actor","actor":"ci","user_id":"user-5"}"#,
        r#"{"kind":"user","user_id":5}"#,
        r#"{"kind":"user","actor":"ci"}"#,
    ] {
        assert_eq!(
            evaluate(&format!("destination := {result}")),
            Err(Invalid),
            "{result}"
        );
    }
}

#[test]
fn destination_evaluation_bounds_source_input_and_result() {
    let source = "package shunt.routing\ndestination := input";
    assert_eq!(
        evaluate_destination(&" ".repeat(shunt_policy::SOURCE_MAX + 1), b"{}"),
        Err(DestinationError::EvaluationFailed)
    );
    assert_eq!(
        evaluate_destination(source, &vec![b' '; 64 * 1024 + 1]),
        Err(DestinationError::EvaluationFailed)
    );
    let output = json!({"kind":"external_actor","actor":"x".repeat(16 * 1024)});
    assert_eq!(
        evaluate_destination(source, &serde_json::to_vec(&output).unwrap()),
        Err(DestinationError::Invalid)
    );
    assert_eq!(
        evaluate_destination(source, b"not JSON"),
        Err(DestinationError::EvaluationFailed)
    );
}

#[test]
fn routing_metadata_can_choose_between_agent_and_actor_in_one_state() {
    let source = r#"package shunt.routing

destination := {"kind": "agent", "pairs": [{"model": "sol", "effort": "medium"}]} if {
    input.workflow.id == "workflow-shunt"
    input.state.id == "state-check"
    input.issue.metadata.manual == false
}

destination := {"kind": "external_actor", "actor": "ci"} if {
    input.workflow.id == "workflow-shunt"
    input.state.id == "state-check"
    input.issue.metadata.manual == true
}
"#;
    let input = |manual| {
        serde_json::to_vec(&json!({
            "project": {"id": "project-shunt"},
            "workflow": {"id": "workflow-shunt"},
            "state": {"id": "state-check"},
            "issue": {"labels": [], "metadata": {"manual": manual}}
        }))
        .unwrap()
    };
    assert_eq!(
        evaluate_destination(source, &input(false)),
        Ok(Destination::Agent {
            pairs: vec![Choice {
                model: "sol".into(),
                effort: "medium".into(),
            }]
        })
    );
    assert_eq!(
        evaluate_destination(source, &input(true)),
        Ok(Destination::ExternalActor { actor: "ci".into() })
    );
}
