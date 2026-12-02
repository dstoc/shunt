mod subset;

use regorus::{CompiledPolicy, Engine, Value};
use std::cell::RefCell;

const SOURCE_MAX: usize = 16 * 1024;
const INPUT_MAX: usize = 64 * 1024;
const OUTPUT_MAX: usize = 16 * 1024;

// The trusted host writes and reads these buffers only between guest calls.
// No allocation or pointer supplied by instance policy crosses the ABI.
thread_local! {
    static INPUT: RefCell<[u8; INPUT_MAX]> = const { RefCell::new([0; INPUT_MAX]) };
    static OUTPUT: RefCell<[u8; OUTPUT_MAX]> = const { RefCell::new([0; OUTPUT_MAX]) };
    static POLICY: RefCell<Option<CompiledPolicy>> = const { RefCell::new(None) };
}

#[unsafe(no_mangle)]
pub extern "C" fn input_ptr() -> *mut u8 {
    INPUT.with(|buf| buf.as_ptr().cast())
}

#[unsafe(no_mangle)]
pub extern "C" fn output_ptr() -> *const u8 {
    OUTPUT.with(|buf| buf.as_ptr().cast())
}

fn read<T>(len: usize, limit: usize, f: impl FnOnce(&str) -> Option<T>) -> Option<T> {
    if len > limit {
        return None;
    }
    INPUT.with_borrow(|buf| f(std::str::from_utf8(&buf[..len]).ok()?))
}

#[unsafe(no_mangle)]
pub extern "C" fn install_v1(len: usize) -> i32 {
    let policy = read(len, SOURCE_MAX, |source| {
        let mut engine = Engine::new();
        engine.add_policy("route.rego".into(), source.into()).ok()?;
        if !matches!(engine.get_modules().as_slice(), [m] if subset::accepts(m)) {
            return None;
        }
        engine
            .compile_with_entrypoint(&"data.route.choices".into())
            .ok()
    });
    let ok = policy.is_some();
    POLICY.replace(policy);
    i32::from(ok)
}

#[unsafe(no_mangle)]
pub extern "C" fn evaluate_v1(len: usize) -> i32 {
    let output = read(len, INPUT_MAX, |json| {
        let input = Value::from_json_str(json).ok()?;
        POLICY.with_borrow(|p| p.as_ref()?.eval_with_input(input).ok()?.to_json_str().ok())
    });
    let Some(output) = output.filter(|s| s.len() <= OUTPUT_MAX) else {
        return -1;
    };
    OUTPUT.with_borrow_mut(|buf| buf[..output.len()].copy_from_slice(output.as_bytes()));
    output.len() as i32
}
