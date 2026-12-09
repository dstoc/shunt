# Core concepts

Before running commands, it helps to see how Shunt's building blocks fit together. Shunt separates **where work lives** (deployments, instances, projects), **how work moves** (workflows and evidence), **who can take the next step** (routing), and **who pays for execution** (runners and consent).

## Resource hierarchy

One Shunt server hosts a **deployment** backed by local SQLite databases. A deployment contains a shared registry (users, keys, runners, and instance inventory) and one or more isolated **instances**.

```mermaid
flowchart TD
    Dep["Deployment<br/>(one server, registry, users, runners)"]
    Dep --> Inst["Instance (e.g. work)<br/>(workflows, routing policy, members)"]
    Inst --> Proj["Project (e.g. work/default)<br/>(projects, agent pairs, journals)"]
    Proj --> Issue["Issue (e.g. work/default/1)<br/>(state visit, comments, labels, artifacts)"]
```

- **Deployment**: One `shunt serve` process and its private data directory (`registry.sqlite3` plus per-instance databases and artifact blobs).
- **Instance**: A logical workspace with a short ID (such as `work`). Instances are strictly isolated from one another: each has its own members, projects, workflow definitions, routing policy, context, activity log, and artifacts.
- **Project**: Lives inside an instance and is addressed as `INSTANCE/PROJECT` (such as `work/default` or `work/ops`). Each project has its own sequential issue numbers (`1`, `2`, `3`, ...), default workflow, pickup pause/archive state, and journals.
- **Issue**: Belongs to one project and is addressed as `INSTANCE/PROJECT/NUMBER` (such as `work/default/1`), or by bare number or UUID when a project is selected. Display names are never used as selectors—always use IDs.

## Participants and credentials

Every request to Shunt uses a typed bearer key in `SHUNT_API_KEY`. The CLI inspects the key type and adapts `--help` automatically.

| Key type | Who holds it | What it can do |
| --- | --- | --- |
| **Direct-user (member)** | A person using the CLI | Manages projects, issues, comments, artifacts, workflows, context, journals, and personal runners within instances they belong to. Instance owners can also manage members, routing policy, integration keys/grants, and restore activation. |
| **Integration** | A CI watcher, bot, or external service | Represents one named external actor (such as `ci`). Can inspect, comment on, and take workflow actions on issues routed to it in granted projects, plus any explicitly granted capabilities (`create-issue`, `direct-move`, `manage-context`, `manage-journals`, `review-proposals`). |
| **Runner** | One registered `shunt runner` daemon | Advertises configured profiles, model/effort pairs, and slot capacity; watches for eligible work; launches and supervises executors. Cannot edit issues or take workflow actions directly. |
| **Agent run** | One launched agent session | Temporary key issued by Shunt at launch, scoped to one run, project, and workflow state. Claims eligible issues in that state, reads/comments on project issues, attaches evidence, and takes workflow actions on claimed issues. Expires when the run ends. |

## Workflows, states, and evidence

A **workflow definition** is a directed graph shared across an instance:

- **States** have stable UUIDs and belong to one of three categories: `backlog`, `active`, or `terminal`.
- **Transitions** are named actions (such as `complete` or `accept`) connecting a source state to a destination state. A transition can restrict which actor types may take it and can require **artifact gates**.
- **State visit**: Each time an issue enters a state, Shunt starts a new state visit. Artifact gates check the latest version of each named artifact published (or reaffirmed) *during the current state visit*. Earlier evidence does not automatically carry over after rework.
- **Optimistic concurrency**: Most writes require the `--base-version` (or `--base-revision` / `--workflow-revision`) you last observed. If the issue or definition changed underneath you, Shunt rejects the write with HTTP 409 so you can inspect the new state before deciding again. For writes that accept `--request-id`, the flag is optional. Shunt generates an ID when omitted and prints `request_id: UUID` on stderr if the command fails after parsing. If the outcome is uncertain, retry the original inputs with `--request-id UUID` as the same writer. If you need to recover even when the process is killed before reporting an error, choose and save the UUID before the first attempt.

## Routing, eligibility, and execution consent

A ready issue is not automatically assigned to an agent. For a runner to launch an agent and claim an issue, **all** of these conditions must hold:

1. **Ready state**: The issue is approved (not quarantined), in an active state, not blocked by an open prerequisite, not marked as a duplicate, not parked, and its project is neither paused nor archived.
2. **Routing destination**: The instance's Rego routing policy evaluates `data.shunt.routing.destination` for the issue and returns a destination—an `agent` with an ordered list of `{model, effort}` pairs, an `external_actor`, `any_actor`, a `user`, or `any_user`.
3. **Runner capacity**: A connected, unpaused runner owned by an instance member must have a free profile slot matching the project selector and one of the issue's routed `{model, effort}` pairs.
4. **Execution consent**: The runner's owner must consent to spending their runner capacity on that issue. In a never-shared instance, issues default to opted in; in a shared instance, issues created by integrations or agents start opted out until a member explicitly opts in with `shunt issue consent`.

Routing decides *who* can act; it never grants authority on its own. Shunt rechecks membership, grants, consent, route freshness, and workflow revision inside the transaction that commits a claim or transition.

## Launch context vs. live journals

- **Context** (`shunt context`) is **frozen at launch admission**. Use it for prompts, pinned Git repository checkouts, skills, and non-secret environment variables. Context resolves from broad to specific (`global` -> `global_state` -> `project` -> `project_state`).
- **Journals** (`shunt journal`) stay **live while agents run**. Each `(project, state)` pair has one shared journal for findings that concurrent or subsequent agents should see without restarting.

## Glossary

| Term | Meaning |
| --- | --- |
| **Claim** | Exclusive reservation of one issue by an admitted agent run for its current state visit. One run can hold multiple claims. |
| **Handoff** | An agent releasing its claim without changing the workflow state when an open prerequisite blocks progress. |
| **Quarantine** | Issues created by an agent start outside the workflow until a member or authorized integration approves (`issue approve`) or rejects (`issue reject`) them. |
| **Park** | Stops pickup of an issue without changing its state. Issues park manually (`issue park`) or automatically after three consecutive stalls; `issue resume` clears the park. |
| **Restore hold** | Safety lock placed on every instance when restoring a backup. Blocks new agent launches and mutations until the original deployment is fenced and the owner runs `restore activate`. |
| **Stop proof** | Verification by the supervising runner daemon that an executor and all its managed child processes have exited before the runner slot is released. |

## Next steps

- [Quickstart](quickstart.md) — Install Shunt and run your first issue end to end.
- [Issues and workflows](issues-and-workflows.md) — Learn day-to-day issue and workflow commands.
- [Routing policies](routing.md) — Route work between agents, integrations, and people.
