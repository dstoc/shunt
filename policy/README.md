# Routing evaluators

## Destination routing

`evaluate_destination` evaluates `data.shunt.routing.destination` using the proposed [destination routing contract](../docs/proposal.md#destination-routing). Pass the operator's Rego source and one JSON snapshot. Regorus evaluates the complete rule and the evaluator checks the result against the five destination kinds. The evaluator reports undefined, conflicting, invalid, and failed results separately. Saturated evaluator capacity reports busy so the caller can retry.

Trusted source uses the pinned Regorus build directly. Calls share the size and concurrency limits below. The dispatcher integration owns snapshot creation, policy activation and revision checks, queue publication, and pickup authority.

## Model and effort evaluator v1

The private `shunt-policy` crate accepts Rego source and a JSON snapshot through `evaluate_v1`. It returns a nonempty set of model and effort pairs. The server validates a replacement with `validate_v1` before saving its source. Dispatch supplies the current issue and runner snapshot. See the [operator API and input fields](../docs/local-tracer.md#instance-routing-policy).

Use `package route` and define only `choices`. For example,

```rego
package route

choices contains {"model": "reviewer", "effort": "high"} if {
    input.issue.workflow_state == "implement"
    input.issue.task == "deep review"
}
```

V1 accepts set rules and complete values, conditions including negation and else, scalar and collection literals, input references, comparisons, membership and the single pure builtin `count(x)`. All allowed expressions are checked in every rule before compilation. Imports, custom functions, comprehensions, variable bindings, other builtins and `with` modifiers are outside this subset. The validator uses Regorus’s pinned typed AST. Review it against upstream AST and semantics before upgrading Regorus.

Each result element has exactly two nonblank string fields, `model` and `effort`. Duplicate pairs collapse and order carries no preference. An empty, undefined or malformed result is a routing error. A valid pair with zero current capacity is still a successful policy result.

## Trust and limits

The owner supplies or authorizes the source. Regorus compiles and evaluates it in the server process, outside the Store lock. The build uses the pinned Regorus version and its minimal feature set. The v1 language validator limits expressions to its supported subset.

At most four calls can validate or evaluate concurrently. Each call creates a fresh engine. Source is limited to 16 KiB, JSON input to 64 KiB, and serialized output to 16 KiB. The output limit applies after evaluation and serialization. Native evaluation shares the server's CPU and memory. The size and concurrency checks place no hard limits on a call's execution time or allocations.

## Build and verify

Run `scripts/all-checks.sh` from the repository root with the pinned native toolchain. See [offline verification](../docs/verification.md#offline-verification).
