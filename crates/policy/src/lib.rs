//! Native evaluation of owner-authorized Shunt routing policies.
mod destination;
pub use destination::{
    Destination, DestinationError, evaluate_destination, valid_actor_name, validate_destination,
};
mod subset;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result, ensure};
use regorus::{CompiledPolicy, Engine, Value};

pub const SOURCE_MAX: usize = 16 * 1024;
const INPUT_MAX: usize = 64 * 1024;
const OUTPUT_MAX: usize = 16 * 1024;
const MAX_ACTIVE: usize = 4;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Choice {
    pub model: String,
    pub effort: String,
}

#[derive(Debug)]
pub struct Busy;
impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("policy evaluator busy")
    }
}
impl std::error::Error for Busy {}

static ACTIVE: AtomicUsize = AtomicUsize::new(0);

struct Slot<'a>(&'a AtomicUsize);
impl<'a> Slot<'a> {
    fn acquire(active: &'a AtomicUsize) -> Result<Self> {
        active
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < MAX_ACTIVE).then_some(n + 1)
            })
            .map_err(|_| Busy)?;
        Ok(Self(active))
    }
}
impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

/// Returns the unordered, nonempty policy result. Runner availability belongs
/// to the dispatcher.
pub fn evaluate_v1(source: &str, input_json: &[u8]) -> Result<BTreeSet<Choice>> {
    ensure!(
        source.len() <= SOURCE_MAX && input_json.len() <= INPUT_MAX,
        "policy source or input exceeds limit"
    );
    let _slot = Slot::acquire(&ACTIVE)?;
    let policy = compile(source)?;
    let input =
        Value::from_json_str(std::str::from_utf8(input_json)?).context("invalid policy input")?;
    let output = policy
        .eval_with_input(input)
        .context("policy evaluation failed")?
        .to_json_str()
        .context("invalid policy result")?;
    ensure!(output.len() <= OUTPUT_MAX, "policy output exceeds limit");
    let rows: Vec<BTreeMap<String, String>> =
        serde_json::from_str(&output).context("expected an array of model and effort objects")?;
    ensure!(!rows.is_empty(), "policy returned no choices");
    rows.into_iter()
        .map(|mut row| {
            ensure!(row.len() == 2, "unexpected choice fields");
            let model = row.remove("model").context("missing model")?;
            let effort = row.remove("effort").context("missing effort")?;
            ensure!(
                !model.trim().is_empty() && !effort.trim().is_empty(),
                "blank model or effort"
            );
            Ok(Choice { model, effort })
        })
        .collect()
}

/// Checks source with the same compiler and validator used by dispatch.
pub fn validate_v1(source: &str) -> Result<()> {
    ensure!(source.len() <= SOURCE_MAX, "policy source exceeds limit");
    let _slot = Slot::acquire(&ACTIVE)?;
    compile(source)?;
    Ok(())
}

fn compile(source: &str) -> Result<CompiledPolicy> {
    let mut engine = Engine::new();
    engine
        .add_policy("route.rego".into(), source.into())
        .context("invalid routing policy v1")?;
    ensure!(
        matches!(engine.get_modules().as_slice(), [module] if subset::accepts(module)),
        "invalid routing policy v1"
    );
    engine
        .compile_with_entrypoint(&"data.route.choices".into())
        .context("invalid routing policy v1")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = r#"package route
choices contains {"model":"absent","effort":"high"} if {
    input.issue.state == "review"
    "deep" in input.issue.labels
    count(input.issue.labels) > 0
}"#;
    const INPUT: &[u8] = br#"{"issue":{"state":"review","labels":["deep"]},"runners":[]}"#;

    #[test]
    fn evaluates_repeatedly_and_deduplicates_choices() -> Result<()> {
        let expected = BTreeSet::from([Choice {
            model: "absent".into(),
            effort: "high".into(),
        }]);
        for _ in 0..3 {
            assert_eq!(evaluate_v1(SOURCE, INPUT)?, expected);
        }
        let dup = r#"package route
choices := [{"model":"absent","effort":"high"},{"effort":"high","model":"absent"}]"#;
        assert_eq!(evaluate_v1(dup, b"{}")?, expected);
        for invalid in [
            "[]",
            "true",
            r#"[["a","x"]]"#,
            r#"[{"model":"a"}]"#,
            r#"[{"model":" ","effort":"x"}]"#,
            r#"[{"model":"a","effort":"x","rank":1}]"#,
        ] {
            assert!(
                evaluate_v1(&format!("package route\nchoices := {invalid}"), b"{}").is_err(),
                "{invalid}"
            );
        }
        assert!(evaluate_v1(SOURCE, b"{}").is_err());
        Ok(())
    }

    #[test]
    fn rejects_unapproved_syntax_in_all_rules_before_evaluation() -> Result<()> {
        for fragment in [
            "choices := time.now_ns() if { false }",
            "choices := [count([rand.intn(input.x, 1)])] if { false }",
            "choices := input.x if { false; net.lookup_ip_addr(input.x) }",
            "choices := input.x if { false; not http.send(input.x) }",
            "choices := input.x if { false } else := uuid.rfc4122(input.x)",
            "choices := input.x if { false; true with input.x as rand.intn }",
            "choices := [x | some x in input.x]",
            "unused := http.send(input.x)\nchoices := input.x",
            "import data.helper\nchoices := input.x",
            "import rego.v1\nchoices := input.x",
            "count(x) := x\nchoices := count(input.x)",
        ] {
            let source = format!("package route\n{fragment}");
            let err = validate_v1(&source).unwrap_err();
            assert!(evaluate_v1(&source, b"{}").is_err(), "{fragment}");
            assert_eq!(err.to_string(), "invalid routing policy v1", "{fragment}");
        }
        Ok(())
    }

    #[test]
    fn bounds_source_input_output_and_slots() -> Result<()> {
        assert!(evaluate_v1(&" ".repeat(SOURCE_MAX + 1), b"{}").is_err());
        assert!(validate_v1(&" ".repeat(SOURCE_MAX + 1)).is_err());
        assert!(evaluate_v1(SOURCE, &vec![b' '; INPUT_MAX + 1]).is_err());
        assert!(evaluate_v1(SOURCE, &[0xff]).is_err());
        assert!(evaluate_v1(SOURCE, b"invalid JSON").is_err());
        let input = format!(
            r#"[{{"model":"{}","effort":"high"}}]"#,
            "x".repeat(OUTPUT_MAX)
        );
        assert!(evaluate_v1("package route\nchoices := input", input.as_bytes()).is_err());
        let active = AtomicUsize::new(0);
        let mut slots = (0..MAX_ACTIVE)
            .map(|_| Slot::acquire(&active))
            .collect::<Result<Vec<_>>>()?;
        assert!(Slot::acquire(&active).is_err());
        slots.pop();
        assert!(Slot::acquire(&active).is_ok());
        Ok(())
    }
}
