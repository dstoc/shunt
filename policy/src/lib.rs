//! Isolated evaluation of the Shunt routing language v1.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    OnceLock,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use wasmtime::{Config, Engine, Instance, Module, Store, StoreLimitsBuilder};

const GUEST: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/shunt_policy_guest.wasm"));
pub const SOURCE_MAX: usize = 16 * 1024;
const INPUT_MAX: usize = 64 * 1024;
const OUTPUT_MAX: usize = 16 * 1024;
const MEMORY_MAX: usize = 8 * 1024 * 1024;
const COMPILE_FUEL: u64 = 20_000_000;
const EVALUATE_FUEL: u64 = 20_000_000;
const DEADLINE_TICKS: u64 = 100;
const MAX_ACTIVE: usize = 4;

#[derive(Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Choice {
    pub model: String,
    pub effort: String,
}

struct Runtime {
    engine: Engine,
    module: Module,
}

impl Runtime {
    fn new() -> Result<Self> {
        let mut cfg = Config::new();
        cfg.consume_fuel(true)
            .epoch_interruption(true)
            .memory_reservation(MEMORY_MAX as u64)
            .memory_reservation_for_growth(0)
            .memory_guard_size(65536)
            .max_wasm_stack(256 * 1024);
        let engine = Engine::new(&cfg)?;
        let module = Module::new(&engine, GUEST)?;
        ensure!(
            module.imports().next().is_none(),
            "policy guest must be import-free"
        );
        let weak = engine.weak();
        std::thread::Builder::new()
            .name("policy-deadline".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_millis(10));
                    let Some(engine) = weak.upgrade() else { break };
                    engine.increment_epoch();
                }
            })?;
        Ok(Self { engine, module })
    }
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

fn runtime() -> Result<&'static Runtime> {
    static SHARED: OnceLock<Result<Runtime, String>> = OnceLock::new();
    SHARED
        .get_or_init(|| Runtime::new().map_err(|e| e.to_string()))
        .as_ref()
        .map_err(|e| anyhow::anyhow!("{e}"))
}

/// Returns the unordered, nonempty policy result. Runner availability belongs
/// to the dispatcher. Each call drops its isolated store on success or error.
pub fn evaluate_v1(source: &str, input_json: &[u8]) -> Result<BTreeSet<Choice>> {
    ensure!(
        source.len() <= SOURCE_MAX && input_json.len() <= INPUT_MAX,
        "policy source or input exceeds limit"
    );
    let _slot = Slot::acquire(&ACTIVE)?;
    evaluate(
        runtime()?,
        source,
        input_json,
        COMPILE_FUEL,
        EVALUATE_FUEL,
        DEADLINE_TICKS,
        MEMORY_MAX,
    )
}

/// Checks the complete source in the same bounded guest used by dispatch.
pub fn validate_v1(source: &str) -> Result<()> {
    ensure!(source.len() <= SOURCE_MAX, "policy source exceeds limit");
    let _slot = Slot::acquire(&ACTIVE)?;
    install(runtime()?, source, COMPILE_FUEL, DEADLINE_TICKS, MEMORY_MAX)?;
    Ok(())
}

type Guest = (
    Store<wasmtime::StoreLimits>,
    Instance,
    wasmtime::Memory,
    usize,
);

fn install(
    rt: &Runtime,
    source: &str,
    fuel: u64,
    deadline: u64,
    memory_limit: usize,
) -> Result<Guest> {
    let limits = StoreLimitsBuilder::new()
        .memory_size(memory_limit)
        .instances(1)
        .memories(1)
        .tables(1)
        .table_elements(65536)
        .trap_on_grow_failure(true)
        .build();
    let mut store = Store::new(&rt.engine, limits);
    store.limiter(|limits| limits);
    store.set_epoch_deadline(deadline);
    store.set_fuel(fuel)?;
    let instance = Instance::new(&mut store, &rt.module, &[])?;
    let memory = instance
        .get_memory(&mut store, "memory")
        .context("missing guest memory")?;
    let input_ptr = instance
        .get_typed_func::<(), u32>(&mut store, "input_ptr")?
        .call(&mut store, ())? as usize;
    memory.write(&mut store, input_ptr, source.as_bytes())?;
    let install = instance.get_typed_func::<u32, i32>(&mut store, "install_v1")?;
    ensure!(
        install
            .call(&mut store, source.len() as u32)
            .map_err(anyhow::Error::from)
            .context("policy compilation trapped")?
            == 1,
        "invalid routing policy v1"
    );

    Ok((store, instance, memory, input_ptr))
}

fn evaluate(
    rt: &Runtime,
    source: &str,
    input: &[u8],
    compile_fuel: u64,
    eval_fuel: u64,
    deadline: u64,
    memory_limit: usize,
) -> Result<BTreeSet<Choice>> {
    let (mut store, instance, memory, input_ptr) =
        install(rt, source, compile_fuel, deadline, memory_limit)?;
    store.set_fuel(eval_fuel)?;
    memory.write(&mut store, input_ptr, input)?;
    let eval = instance.get_typed_func::<u32, i32>(&mut store, "evaluate_v1")?;
    let len = eval
        .call(&mut store, input.len() as u32)
        .map_err(anyhow::Error::from)
        .context("policy evaluation trapped")?;
    let Ok(len) = usize::try_from(len) else {
        bail!("invalid policy input or result")
    };
    ensure!(len <= OUTPUT_MAX, "policy output exceeds limit");
    let ptr = instance
        .get_typed_func::<(), u32>(&mut store, "output_ptr")?
        .call(&mut store, ())? as usize;
    let bytes = memory
        .data(&store)
        .get(ptr..ptr.checked_add(len).context("invalid output range")?)
        .context("invalid output range")?;
    let rows: Vec<BTreeMap<String, String>> =
        serde_json::from_slice(bytes).context("expected an array of model and effort objects")?;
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
    fn evaluates_with_no_imports_or_external_state() -> Result<()> {
        assert_eq!(runtime()?.module.imports().count(), 0);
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
            let err = evaluate(
                runtime()?,
                &format!("package route\n{fragment}"),
                b"{}",
                COMPILE_FUEL,
                EVALUATE_FUEL,
                DEADLINE_TICKS,
                MEMORY_MAX,
            )
            .unwrap_err();
            assert_eq!(err.to_string(), "invalid routing policy v1", "{fragment}");
        }
        Ok(())
    }

    #[test]
    fn enforces_each_execution_budget() -> Result<()> {
        let rt = runtime()?;
        let compile = evaluate(
            rt,
            SOURCE,
            INPUT,
            10_000,
            EVALUATE_FUEL,
            DEADLINE_TICKS,
            MEMORY_MAX,
        )
        .unwrap_err();
        assert!(format!("{compile:#}").contains("fuel"), "{compile:#}");
        let eval = evaluate(
            rt,
            SOURCE,
            INPUT,
            COMPILE_FUEL,
            1,
            DEADLINE_TICKS,
            MEMORY_MAX,
        )
        .unwrap_err();
        assert!(format!("{eval:#}").contains("policy evaluation trapped"));
        assert!(format!("{eval:#}").contains("fuel"));
        let expired = evaluate(
            rt,
            SOURCE,
            INPUT,
            COMPILE_FUEL,
            EVALUATE_FUEL,
            0,
            MEMORY_MAX,
        )
        .unwrap_err();
        assert!(format!("{expired:#}").contains("interrupt"));
        // The shipped guest cannot instantiate in a single 64 KiB Wasm page.
        let small = evaluate(
            rt,
            SOURCE,
            INPUT,
            COMPILE_FUEL,
            EVALUATE_FUEL,
            DEADLINE_TICKS,
            65536,
        )
        .unwrap_err();
        assert!(format!("{small:#}").contains("memory"), "{small:#}");

        Ok(())
    }

    #[test]
    fn bounds_host_input_output_and_slots() -> Result<()> {
        assert!(evaluate_v1(&" ".repeat(SOURCE_MAX + 1), b"{}").is_err());
        assert!(evaluate_v1(SOURCE, &vec![b' '; INPUT_MAX + 1]).is_err());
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
