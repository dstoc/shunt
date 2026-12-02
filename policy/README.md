# Routing evaluator v1

The private `shunt-policy` crate accepts Rego source and a JSON snapshot through `evaluate_v1`. It returns a nonempty set of model and effort pairs. The server validates a replacement with `validate_v1` before saving its source. Dispatch supplies the current issue and runner snapshot. See the [operator API and input fields](../docs/local-tracer.md#instance-routing-policy).

Use `package route` and define only `choices`. For example,

```rego
package route

choices contains {"model": "reviewer", "effort": "high"} if {
    input.issue.workflow_state == "implement"
    input.issue.task == "deep review"
}
```

V1 accepts set rules and complete values, conditions including negation and else, scalar and collection literals, input references, comparisons, membership and the single pure builtin `count(x)`. All allowed expressions are checked in every rule before compilation. Imports, custom functions, comprehensions, variable bindings, other builtins and `with` modifiers are outside this subset. The validator uses Regorus’s pinned typed AST. Review it against upstream AST and semantics before upgrading the guest.

Each result element has exactly two nonblank string fields, `model` and `effort`. Duplicate pairs collapse and order carries no preference. An empty, undefined or malformed result is a routing error. A valid pair with zero current capacity is still a successful policy result.

## Execution bounds

At most four calls compile and evaluate concurrently. Each call uses a fresh Wasmtime store with one 8 MiB guest memory, a 256 KiB Wasm stack limit and one table capped at 65,536 entries. The host shares one module compiled from the shipped guest. Each call accepts up to 16 KiB of source and 64 KiB of JSON. The host reads at most 16 KiB of result bytes. Pointers returned by the guest are offsets into Wasmtime-managed memory.

Compilation (including parsing and structural validation) and evaluation (including input parsing and result serialization) each receive 20 million fuel units. Both share an epoch deadline of 100 ticks. A host thread advances the epoch every 10 ms, subject to host scheduling. The first call also initializes the fixed Wasmtime module. The deadline applies to guest work. Host memory includes fixed engine and native code overhead as well as the bounded per-call work. The store is discarded after each call, including traps.

## Build and verify

Run `scripts/all-checks.sh` from the repository root. The pinned toolchain includes `wasm32-unknown-unknown`. Cargo builds the guest from `guest/src` and its own lockfile, then embeds that artifact in the host crate. Native tests execute the same guest with Wasmtime and check that it imports nothing. The build uses the workspace release toolchain and the guest release profile.

The host and guest share Cargo’s registry cache and inherit `CARGO_NET_OFFLINE`. See the [offline verification instructions](../docs/verification.md#offline-verification).
