//! The same source can be installed once for a scheduler test with three
//! issues. The caller can distinguish invalid output from a valid pair before
//! consulting capacity, even when the eligible issue is last in the queue.
use shunt_policy::{Choice, evaluate_v1};
use std::collections::BTreeSet;

const BY_TASK: &str = include_str!("../../../tests/fixtures/routing/dispatch-by-task.rego");

#[test]
fn one_policy_can_yield_empty_unavailable_and_eligible_results() {
    fn evaluate(task: &str) -> anyhow::Result<BTreeSet<Choice>> {
        let snapshot = serde_json::json!({"issue": {"task": task, "workflow_state":"implement"},
            "runners":[{"free_slots":1, "capabilities":[{"model":"local-command","effort":"fixed"}]}]});
        evaluate_v1(BY_TASK, &serde_json::to_vec(&snapshot)?)
    }

    let empty = evaluate("empty result").unwrap_err();
    assert_eq!(empty.to_string(), "policy returned no choices");
    for (task, model) in [
        ("wait for capacity", "unavailable"),
        ("eligible", "local-command"),
    ] {
        let choice = Choice {
            model: model.into(),
            effort: "fixed".into(),
        };
        assert_eq!(evaluate(task).unwrap(), BTreeSet::from([choice]));
    }
}
