# Routing evaluators

## Destination routing

The live server uses `data.shunt.routing.destination` to route ready issues. Use `package shunt.routing` and define one complete `destination` rule. For user-facing routing documentation and examples, see [Routing policies](../../docs/guides/routing.md). This minimal program is used by the [local tracer](../../docs/local-tracer.md#run-one-issue).

```rego
package shunt.routing
destination := {"kind":"agent","pairs":[{"model":"local-command","effort":"fixed"}]}
```

The evaluation snapshot contains `input.project.id`, `input.workflow.id`, `input.state.id`, and `input.issue` with `id`, `task`, `labels`, and `metadata`. Workflow and state identifiers are canonical UUIDs. The local tracer supplies an empty label list and an empty metadata object. The evaluator accepts five exact object shapes.

| Kind | Additional field |
| --- | --- |
| `agent` | `pairs` with a nonempty ordered array of `{"model": ..., "effort": ...}` objects. The agent is scoped to the input's project and state. |
| `external_actor` | `actor` with an actor name. The local tracer configures `tracer`. |
| `any_actor` | None. The configured external actor can pick up the route. |
| `user` | `user_id` with a user identifier. |
| `any_user` | None. |

The last two shapes are recognized by the evaluator. The local tracer's supported pickup paths are the state-agent and configured external-actor queues. A destination grants neither claim nor action authority on its own. The server checks route freshness, runner authority, and capacity. At launch, it selects the first listed pair that a free profile on the requesting runner offers. At claim time, the current route must include the run’s pair.

The owner reads or replaces the source at [`/instances/{instance}/v1/policy`](../../docs/local-tracer.md#instance-routing-policy). The server parses nonempty source before updating its revision. It evaluates a snapshot outside the Store lock and checks that the issue version, current state entry, workflow revision, and policy revision still match before publishing a route. Ready issues without a program are held. Undefined, conflicting, invalid, or failed results also hold the issue. A busy evaluator defers the evaluation until capacity becomes available.

## Trust and limits

The owner supplies trusted source. Destination routing uses pinned Regorus in the server process. Up to four evaluations can run concurrently. Each evaluation uses a fresh engine, with a 16 KiB source limit, a 64 KiB JSON input limit, and a 16 KiB limit on the serialized destination. The destination limit is checked after evaluation. These limits do not impose a hard bound on evaluation time or allocation.

## Build and verify

Run `scripts/all-checks.sh` from the repository root with the pinned native toolchain. See [offline verification](../../docs/contributing/verification.md#offline-verification).
