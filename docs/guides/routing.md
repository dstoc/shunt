# Routing policies

Each Shunt instance has one optional Rego routing policy that decides who can act on a ready issue. A fresh instance starts with no policy, so ready issues stay held until an authorized operator installs one.

Routing decides **who** is eligible to take the next step. It never grants claim or action authority on its own—Shunt still checks membership, integration grants, workflow actor restrictions, execution consent, and runner capacity inside the transaction that commits work.

## Inspect and update the policy

The instance owner or an integration with `manage-routing-policy` can read and replace the policy. Grant this capability only to a trusted policy author: the policy evaluates eligible work across the instance and can change routing for any project. Project grants do not limit the scope of the policy, and policy authorship does not grant project access.

Use an explicit instance when inspecting or replacing the policy:

```sh
shunt --instance work routing show
base=$(shunt --instance work routing show | jq -er .revision)
shunt --instance work routing set routing.rego --base-revision "$base"
```

Use `routing set - --base-revision "$base"` to read Rego from stdin. An empty file or empty stdin removes the policy. The HTTP API accepts the same operations as `GET` and `PUT` on `/instances/work/v1/policy`. Send `{"base_revision":N,"source":"..."}` to replace it.

Shunt parses nonempty Rego source before advancing the policy revision and re-evaluates ready issues against the new policy. Existing live claims are not revoked when a policy changes, though new actions and fresh pickup follow the updated route.

## Policy structure and input

Define `package shunt.routing` with one complete `destination` rule. For each ready issue, Shunt passes an `input` snapshot with these fields:

| Field | Description |
| --- | --- |
| `input.project.id` | Stable project ID (for example, `"default"` or `"ops"`). |
| `input.workflow.id` | Canonical workflow UUID. |
| `input.state.id` | Canonical current workflow state UUID. |
| `input.issue.id` | Canonical issue UUID. |
| `input.issue.task` | Issue title string. |
| `input.issue.labels` | Array of exact, case-sensitive label strings on the issue. |
| `input.issue.metadata` | JSON metadata object on the issue. |

## Destination shapes

The `destination` rule must evaluate to one of five exact object shapes:

| `kind` | Additional field | Meaning |
| --- | --- | --- |
| `"agent"` | `pairs`: nonempty ordered array of `{"model": "...", "effort": "..."}` | Eligible for an agent run in the issue's project and current state. Pairs are tried in order at launch. |
| `"external_actor"` | `actor`: integration actor name (for example, `"ci"`) | Routed to that named integration actor (which also needs a current project grant). |
| `"any_actor"` | None | Routed to any authorized external actor with a matching project grant. |
| `"user"` | `user_id`: deployment user ID (for example, `"alice"`) | Routed to that specific instance member. |
| `"any_user"` | None | Routed to any member of the instance. |

## Examples

### Minimal single-pair agent policy

Send every ready issue to an agent running `local-command/fixed`:

```rego
package shunt.routing

destination := {
  "kind": "agent",
  "pairs": [{"model": "local-command", "effort": "fixed"}],
}
```

### Route by state and label across agents, people, and CI

Route `Implement` issues to a preferred model/effort pair with a fallback, route `Check` issues with a `manual-check` label to any instance member, and route other `Check` issues to a `ci` integration:

```rego
package shunt.routing

implement_state := "11111111-1111-4111-8111-111111111111"
check_state := "22222222-2222-4222-8222-222222222222"

destination := {
  "kind": "agent",
  "pairs": [
    {"model": "sonnet", "effort": "high"},
    {"model": "sonnet", "effort": "medium"},
  ],
} if {
  input.project.id == "default"
  input.state.id == implement_state
}

destination := {"kind": "any_user"} if {
  input.project.id == "default"
  input.state.id == check_state
  "manual-check" in input.issue.labels
}

destination := {"kind": "external_actor", "actor": "ci"} if {
  input.project.id == "default"
  input.state.id == check_state
  not ("manual-check" in input.issue.labels)
}
```

> Replace `implement_state` and `check_state` with the actual state UUIDs from `shunt --instance work workflow show WORKFLOW_ID`.

## How routed pairs interact with runners

For an `"agent"` destination, two lists must overlap:

1. **The routed `pairs` list** returned by the policy (ordered by preference).
2. **A free runner profile's `models` list** on an authorized, unpaused runner with execution consent.

At **launch time**, Shunt selects the first pair in the routed `pairs` array that a free profile on the requesting runner offers; it does not wait for another runner. At **claim time**, the issue's current route must still include the run's pair.

If no free runner slot can serve any of the routed pairs, `issue show` reports `pickup_hold_reason: "agent_pair_unavailable"`. To stop new agent pickup for a specific project or state queue, stop routing those issues to agents in the policy (existing claims can still finish).

## Holds, freshness, and limits

- **Policy holds**: Ready issues without an installed policy—or whose evaluation is undefined, conflicting, invalid, or errors—are held rather than dispatched. Inspect `route` in `shunt issue show` to see why an issue is held.
- **Freshness**: Shunt evaluates policies outside the database write lock and verifies that the issue version, current state visit, workflow revision, and policy revision still match before publishing the route.
- **Limits**: The policy is trusted owner-supplied code evaluated in-process with Regorus. Up to **4** evaluations run concurrently, with limits of **16 KiB** for source, **64 KiB** for JSON input, and **16 KiB** for the serialized destination.

## Next steps

- [Runners](runners.md) — Configure runner profiles, slot caps, and executor wrappers.
- [Integrations](integrations.md) — Grant a named external actor access to receive `external_actor` or `any_actor` routes.
- [Issues and workflows](issues-and-workflows.md) — Inspect `route`, `effective_status`, and `pickup_hold_reason` on issues.
