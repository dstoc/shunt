# Proposal: Shunt

Shunt is a self-hosted work orchestrator written in Rust. An issue carries work across people, external programs, and agents. Runners launch agents for a project and workflow state. A ready issue routes to an agent or an actor. Agents choose which routed issues to claim, and workflows define how participants can advance them. The routing policy chooses acceptable model and effort pairs for each issue. Users and integrations use the same Shunt API, with a CLI as the primary human interface.

## Motivation and product boundary

Consider an engineer breaking an issue into three prerequisites. A supervisor can approve the proposed issues before agents pick them up. Two Implement agents can choose different prerequisites, or one can claim related work and handle it together. Their parent can wait for them, and a GitHub integration can advance a child when CI passes. The engineer can reconstruct the work from the CLI after the agent and its workspace are gone.

Shunt is a greenfield project. This proposal defines first-release acceptance and the broader product requirements. Use Shunt’s goals to resolve open questions. The pinned Tines sources provide engineering examples. Early Shunt contracts, schemas, and commands can change when a better design serves these goals. Update their callers, tests, and documentation together and remove superseded paths. Maintain forward upgrades between supported released database schemas under the [migration rules](../AGENTS.md#database-schema-migrations). The first migration implementation defines the supported starting release. Backup and restore compatibility is a separate contract. [Lessons from Tines](https://github.com/dstoc/shunt/blob/main/docs/contributing/tines-lessons.md)

The current scope includes ordinary issue creation and authorized workflow actions by people and external actors. [Bulk transfer and cutover tooling](#bulk-transfer-and-cutover-tooling) is deferred.

### First-release scope

The first release serves one owner and one configured project in a self-hosted instance. The owner operates the runner. External actors take configured actions on issues routed to them. The direct owner can use `shunt issue move` to move an approved issue to a different backlog, active, or terminal state. The move starts a new state entry and revokes the issue's live claim in the same transaction.

The first release includes project pickup pause and resume, owner claim revocation, agent cancellation, and verified process stop. Scoped external direct moves, per-runner pause and resume, and execution-access withdrawal are deferred. [First-release acceptance](#first-release-acceptance) defines the release gates. Multiple projects, instance sharing, and operation across instances remain [later delivery gates](#later-delivery-gates). The architecture and logical records below describe the broader design.

### The Shunt manifesto

See the [Shunt manifesto](https://github.com/dstoc/shunt/blob/main/manifesto.md) for the project principles.

- **Keep Shunt small.** It should be practical to host yourself and simple enough to understand when something goes wrong.

- **Let the issue outlive the run.** Someone picking up an issue should be able to tell what happened, what remains, and why.

- **Give people and programs a place in the workflow.** Work should be able to pass naturally between a person and an automated participant in either direction.

- **Let each team choose how to run its work.** Different tasks call for different models and levels of effort. Operators should be free to change those choices as their needs change.

- **Give runners room to evolve.** A team should be able to change the tools that execute its work without redesigning its workflows.

- **Share work on the owner’s terms.** Each person decides where their resources may be used and how much authority to delegate.

- **Make work easy to follow from outside.** People and their tools should be able to see what changed and pick up where they left off.

- **Respect the context of a decision.** When work changes underneath someone, give them a chance to reconsider an action that depended on what they saw.

## Architecture and storage

Build the server, CLI, runner daemon, and executor in Rust. The server owns authorization, destination routing, claim arbitration, and durable state. The CLI is an API client. A runner watches for eligible work and supervises executors locally or across an execution boundary. An executor prepares the project and state workspace and starts the agent harness. The executor may be a subcommand of the runner binary.

```mermaid
flowchart TD
    CLI["Shunt CLI"] --> API["Shunt server"]
    Actor["External actor"] --> API
    API --> DB["SQLite and artifacts"]
    API -->|Work availability| Runner["Runner daemon"]
    Runner -->|Launch and supervise| Executor["Executor and agent harness"]
    Executor -->|Read, claim, and update issues| API
```

Use one deployment mode with local SQLite databases and one or more named instances. A one-instance installation uses the same registry, routing, and backup and restore as a multi-instance installation. Setup can provision the first named instance. A practical Rust stack is Tokio and Axum for transport, Serde for contracts, rusqlite for persistence, and Clap for the CLI. Keep domain operations shared across API entry points. Separate process supervision and harness adapters from the server. A broker, independent scheduler service, and network filesystem are unnecessary for this deployment.

### Logical schema

The registry answers who owns a resource, who can access an instance, and which runners are connected. An instance database answers what happened to the work. Stable opaque identifiers connect these boundaries. Project-local issue numbers remain convenient for people. Use `instance/project` to name a project and `instance/project/number` to name an issue by number. The CLI can use a selected project for bare numbers. Instance-wide operations name only the instance. The CLI and project-scoped API require a human caller to select the instance and project; a run key already identifies both. Some older instance-scoped HTTP routes, such as unqualified context reads, still resolve the default project. Retire those aliases separately; the external actor watch retains its documented default-project scope. The following logical records and constraints describe the broader design. The first release implements the records it needs for one owner and one project.

| Store | Records | Important relationships and invariants |
| --- | --- | --- |
| Registry | Users, instances, grants, keys, actor permissions, runners, capabilities | One owner per key, runner, and instance. An instance grant confers membership and read/write access across its projects. Record whether an instance has ever been shared and whether each runner is paused. Store key identity separately from bearer material. |
| Private user log | Sequence, timestamp, change kinds, resource references | One sequence per user. Top-level changes are readable only in that user’s authorized context. Sharing an instance does not expose this log to another member. |
| Instance definitions | Projects, named workflows, states, named transitions, context, and routing program revisions | Each instance holds named workflow definitions that its projects can share. Each workflow has one current definition. Track project archival and pickup pause independently. Stable state IDs survive display-name changes. Each instance has at most one active Rego routing policy. Instance-wide context is the least specific scope. |
| Instance work | Issues, labels, metadata, per-issue user consent, current routes, links, comments, review decisions | Unique issue number within project. Store the workflow identity, current state ID, issue version, and agent run that created a proposed issue. Validate link endpoints within the instance. |
| Execution | Agent runs, launch inputs, issue claims and outcomes, sequenced logs, usage | One run per launched agent. Each run can own multiple claims. Each issue has at most one live claim, tied to its current state entry. |
| Evidence | Context versions, journals, artifact versions and manifests | Immutable evidence references and ordered versions. |
| Instance activity | Sequence, timestamp, actor key ID, resource IDs, change kinds, issue state, agent run and claim attribution | Persist the mutation and its event together. A single mutation can identify several affected issues. |

Keep artifact bytes in instance-owned, content-addressed storage. Stage and verify bytes before committing references. Use foreign keys, uniqueness constraints, short write transactions, and an explicit schema version. Persist a claim and its activity event before confirming pickup. Serialize runner capacity reservations across instances, recheck access at launch and claim time, and rebuild outstanding reservations from durable agent runs on restart.

## Users, keys, and execution consent

### Identity and authority

- **User** is a Shunt account that can act with a direct-user key and receive routed work.

- **Member** is a user with instance-wide read and write access through ownership or a membership grant.

- **Owner** is the user who owns a specific instance, runner, or key.

- **Operator** is a user exercising administrative authority for an operation, such as installing a routing policy or releasing a restore hold.

The instance owner grants and revokes membership. Members can manage work across the instance, including projects, shared workflows, context at every scope, issues, and artifacts. Members can revoke claims or pause project agent pickup across the instance. Workflow actor restrictions still apply to individual actions. The instance owner manages the trusted routing policy and confirms release of the restore hold. Each user controls their own keys, runners, and execution consent, and their private activity stays scoped to that user.

### Authentication keys

| Key type | Who uses it | Authority |
| --- | --- | --- |
| Direct-user | A person using the CLI | Acts as the user within their instance access and resource ownership. Takes human workflow actions, manages resources the user owns, and grants or withdraws the user's consent to spend runner capacity on an issue. |
| Integration | A CI watcher, ChatGPT Dot, or supervisor service | Reads and subscribes within its granted scope. Represents one named external actor. On issues currently routed to it in granted projects, it can inspect issue details, read current comments and retained artifacts, append comments, attach evidence and take configured actions. Each same-project blocker or duplicate link it changes needs a routed endpoint unless it has a relation grant. Extra capabilities are explicit grants. In a granted project, `edit-issue` allows editing issue titles, descriptions, labels, and relations, and appending comments without a route. All relation endpoints must be granted. Integrations cannot edit existing comments. `direct-move` remains separate. |
| Runner | One registered runner daemon | Advertises its capabilities and capacity, watches for eligible work, and registers and reconciles its own agent runs. The runner key authorizes daemon operations. Issue edits and workflow actions require an authorized user, integration, or agent run key. |
| Agent run | One launched agent session | Fetches launch inputs, claims eligible issues in its configured project and state, makes permitted project-level and claim-scoped changes, and reports its own run. The credential expires with the run. |

### Key and client configuration

Bootstrap the first owner locally. Manage key registrations, grants, rotation, and revocation through the CLI. Store the key type, owner, and stable audit ID separately from bearer material. Preserve historical attribution when a credential is rotated or revoked.

- **Direct-user.** Name the key and bind it to its user. The user record holds instance access.

- **Integration.** Set the owner, allowed instance and project scope, one external actor name per key for the first release, and the granted capabilities. The workflow identifies the actor eligible for each action. For example, a `ci` key can follow `Check` and submit its configured CI action, while a `supervisor` key can approve or reject quarantined issues.

- **Runner.** Register the runner under its owner with a stable ID and configured name. Configure named harness profiles, each with instance or project pickup scopes, model and effort pairs, and a slot cap. One daemon uses one runner key and a shared slot cap.

- **Agent run.** Shunt issues the temporary key at launch and binds it to the run ID, runner, project, and workflow state. The executor receives that key for the session. Claim-scoped requests also carry the claim ID.

Configure the CLI, integration, and runner with the server URL and their own credentials.

### Execution consent

| Issue creation | Initial consent for the creator’s runners |
| --- | --- |
| Nonterminal issue in a shared instance, direct-user key | Opted in by default. The creator can opt out. |
| Nonterminal issue in a shared instance, integration or agent key | Opted out until the owner personally opts in with a direct-user key. |
| Nonterminal issue in a never-shared instance | Opted in by default. Agent-created issues still require supervisor review. |
| Issue created done | Record no execution-consent choice. |

A runner inherits its owner's instance access and issue opt-ins. Shunt checks consent when advertising claimable work and when committing a claim. Personal consent changes require a direct-user key. Supervisor approval is an independent decision. [Tines shared-project consent](https://github.com/tbuckley/tines/blob/264c86dcd2577924be4fa5e50ca231be18f036c4/docs/shared-projects.md) Recheck access and consent on claim-scoped writes. If membership, runner authorization, or issue consent is withdrawn, revoke any claim that depended on it without a strike. Re-evaluate that issue's effective status and pickup eligibility. If membership or the runner credential is revoked, end the affected agent's authority in that instance. Restoring access requires a new claim.

An agent run key can read every issue in the project, create quarantined issues, and post ordinary comments on issues in its project. A claim excludes other claims but does not prevent an otherwise authorized comment. It can edit the description and labels of issues it holds, attach evidence, and take valid workflow actions while its claim is current. It can add permitted relations in either direction involving a claimed issue or the new issue in the same create request, within its project, including making an unclaimed issue wait on a claimed issue. It can edit relations on issues it holds. Apply the usual endpoint authorization and graph checks. Claim-scoped writes identify the claim they rely on. Recheck agent and claim authority in the write transaction. Keep long-lived user and runner credentials with their holders.

## Issues and workflows

Issues have a title and an optional Markdown description. Support project-local issue references, search, labels, and comment corrections. The broader project design includes defaults and archive/unarchive. Authorized callers use ordinary APIs to create, inspect, and update project and context records.

When adding project-aware storage or operations, resolve the project at the boundary and pass its explicit ID through those operations. Scope project-owned queries and issue-number allocation to that ID. New project-scoped API operations do not use the default-project adapter.

Issue numbers are unique within the stored project, and the issue-list seek cursor binds its bounds to that project. Keep allocation, lookup by number, and cursor handling scoped to the selected project. New comments, exports, and links use the stable opaque `issues.id` for identity, as runs, relationships, and activity already do. They can also display the project-local issue number. Setup provisions a default project in a fresh database. Each project can have its own issue 1.

Workflow definitions are shared within an instance. Projects can use one or more named workflows, and multiple projects can use the same definition. An issue belongs to a project and refers to its workflow and current state. Select a default shared workflow when creating a project and allow members to change it later. New issues use that default unless creation names another workflow. Existing issues keep their workflow and state when the project default changes.

States and transitions have stable IDs and named actions. Preserve the recorded interpretation of past transitions and run results when the current definition changes.

Every configured action uses the issue version and current definition revision observed by the caller. Check both in the transaction that checks the current state entry, actor authority, and action requirements. If either observation is stale, the caller must inspect the current issue and definition before deciding again. A normal routed actor action also supplies the observed routing decision. Check that the caller still matches the current destination.

### Project lifecycle

A member can archive or unarchive any project in the instance. Pause project pickup before archiving. Pause blocks new agent launches and claims. Existing agents can finish their work. An authorized owner can cancel a run explicitly. Archive never cancels a run.

In one transaction, require pickup to be paused and check that the project has no active claims, pending reservations, running agents, or unresolved verified-stop holds. If any condition fails, leave the project unchanged and report which condition blocks archive.

Archived work is read-only. Editing a cross-project relation writes to both endpoint issues, so both projects must be unarchived. Issues, links, artifacts, and run history remain accessible to authorized readers. A late exact retry of a successful request can return its recorded result under the existing replay rules without repeating the write or reopening work. An archived issue’s displayed blocker status follows its live prerequisites. Changes to those prerequisites do not advance the archived issue’s version or write activity for it. Unarchiving rechecks dependencies and invalidates stale observations before fresh work can act on them. It restores writes and leaves pickup paused until an operator explicitly resumes pickup.

### Workflow schema

Use the Tines workflow graph as the basis for the definition. Each issue stores its project ID, workflow ID, and current state entry. A definition edit applies to issues using that workflow across the instance. Historical actions retain their recorded interpretation. [Tines workflow types](https://github.com/tbuckley/tines/blob/264c86dcd2577924be4fa5e50ca231be18f036c4/packages/shared/src/types.ts#L236)

| Record | Fields |
| --- | --- |
| Workflow | Stable ID, instance-unique name, optional description, current definition revision, and initial state ID. |
| State | Stable ID, name, display position, and category (`backlog`, `active`, or `terminal`). |
| Transition | Stable ID, action name, source and destination state IDs, optional actor restrictions, and optional artifact requirements. |
| Artifact requirement | Artifact name, optional kind, and optional content-type prefix where applicable. The matching artifact version is recorded with the transition. |

Validate unique state names and references within the workflow. Require at least one state. The initial state can be backlog or active, including an active state routed to a human or an external actor. Reject self-transitions and action names that differ only by case within the same source state. Distinct actions may share the same destination. Rework and reopening can use explicit transitions. An authorized direct move can override the state without taking a transition. It can select a state in another workflow in the same instance, but cannot move an issue to another project or bypass proposal approval. [Tines workflow validation](https://github.com/tbuckley/tines/blob/264c86dcd2577924be4fa5e50ca231be18f036c4/apps/web/src/lib/server/api/workflows.ts#L184)

Create and inspect definitions through the API. Members can edit a shared workflow at its observed revision. Preserve state and transition IDs across edits. Reject stale updates. Reject deletion of a workflow or state while any live reference would remain after the change. Live references include project defaults, workflow initial states and transition endpoints, current issue states, active agent runs, context and journals, and connected runner scopes. Report the blocking references so a member can move or clear them. Historical runs, transitions, and evidence remain readable after deletion. Install definitions in a named instance through the workflow API, not through a server startup flag. Store prompts and other guidance in scoped context records.

#### Example workflow

`Implement` is the initial state in this example. The routing policy selects the model and effort pairs available to Implement agents.

| State | Category | Action | Destination state | Required artifact |
| --- | --- | --- | --- | --- |
| Implement | Active | Submit for check | Check | Pull request reference |
| Check | Active | Accept | Done | CI result |
| Check | Active | Send back | Implement | None |
| Done | Terminal | Reopen | Implement | None |

The routing program sends Implement issues to state agents. It sends Check issues with the `manual-check` label to eligible users and other Check issues to `ci`. The workflow can authorize both for the Check actions. The Reopen action is available to an authorized user from the terminal state.

### Workflow state and effective status

Expose the configured workflow state and the effective issue status side by side in the CLI and API. For example, an issue can be in `Implement` and have effective status `blocked`. Use the first matching row to determine the status. Expose active claims, effective blockers, the routing destination, and pickup holds as separate details.

| Precedence | Effective status | When it applies |
| --- | --- | --- |
| 1 | `quarantined` | The issue awaits supervisor approval. |
| 2 | `terminal` | The issue is in a terminal workflow state, such as Done or Obsolete. |
| 3 | `backlog` | The issue is in a backlog state and awaits activation. |
| 4 | `claimed` | An agent holds a live claim for this state entry. An effective blocker can coexist with the claim. |
| 5 | `blocked` | The issue is in an active state, has no live claim, and has an effective blocker. |
| 6 | `parked` | The issue is in an active state and pickup has been suspended after repeated stalls. |
| 7 | `ready` | The issue is in an active state and no earlier row applies. Its current route determines which normal pickup queue it can enter. |

A blocker advances the issue version immediately, including while an issue is `claimed`. The claim stays live until released, revoked, or expired. If an issue is both blocked and parked, clearing the last blocker reveals `parked` until it is resumed. Unblocking a backlog issue leaves it in backlog. Unblocking an active issue makes it ready when no other hold applies.

The diagram follows one visit to an active state. A workflow transition ends that visit and any claim. Shunt evaluates the destination using the table again. Ready issues can route to either an agent or an actor.

```mermaid
stateDiagram-v2
    state Check <<choice>>
    [*] --> Quarantined: Proposed issue
    [*] --> Check: Enter active state
    Quarantined --> Check: Approved into active state
    Quarantined --> [*]: Rejected
    Check --> Blocked: Effective blocker
    Check --> Parked: No blocker and retries parked
    Check --> Ready: No blocker and retry allowed
    Ready --> Claimed: Agent claim accepted
    Ready --> [*]: Routed actor transition
    Ready --> Blocked: Blocker added
    Claimed --> Claimed: Blocker added
    Claimed --> Blocked: Explicit blocker handoff
    Claimed --> Check: Claim expires or stalls
    Claimed --> [*]: Workflow transition
    Blocked --> Check: Last blocker clears
    Parked --> Check: Resumed or blocker added
```

### Dependencies, supervisor review, and handoff

Support blocking and duplicate relations, including cross-project links inside an instance where authorized. Create an issue and its initial links atomically. Evaluate each direct blocker using the effective completion of its canonical issue. Follow duplicate chains to find that issue. Validate new links against cycles and self-dependencies, and expose which prerequisite holds work. An issue’s other fields do not inherit the state or version of every issue reachable from it.

Every issue created by an agent begins in quarantine across all instances and workflows. A supervisor approves the issue for entry into the workflow’s current initial state. A run can create a standalone issue in its project and workflow without holding a claim. At creation the run can link the new issue in either direction to existing issues in its project, without a claim. Rejection clears its blocking effect immediately. If it was the last effective blocker, advance the dependent issue’s version and notify its subscribers. An issue in quarantine continues to show quarantine regardless of its own dependencies.

An agent releases a claim by taking a valid workflow transition or explicitly handing the issue off to an effective blocker. The agent identifies the issue and its observed version within its authenticated execution. Validate the blocker and record the handoff and release in one transaction. A blocker handoff keeps the issue in its current workflow state and counts as progress even if the blocker clears immediately afterward. An authorized claim can report that it has an effective blocker across projects. Inspection and handoff receipts show issue identities only for blockers whose declared and canonical issues are both in the run’s project. Exact handoff retries use the original recorded evidence with the same visibility rule. The owner can read the full evidence in run history. An authorized external transition revokes the old claim in the transition transaction. A member can also revoke a claim directly while leaving the workflow state unchanged. Recheck the issue's eligibility for a new claim. Returning to the same state creates a new state entry and requires a new claim. The former agent can still use the same project-level permissions it has on any unclaimed issue.

### External actors and acceptance

A routed user acts with a direct-user key. A routed external actor acts with an integration key for that actor. The actor follows its authorized queue and reads the current issue and route before acting. For a Check issue routed to `ci`, the watcher reads the linked pull request, checks CI, and submits an authorized transition against the issue version and routing decision it inspected. A changed PR reference or destination requires a new decision.

Represent acceptance milestones as ordinary issues with criteria, prerequisites, evidence, and an ordinary workflow state routed to an external actor. Accept and Reopen are named transitions. Preserve the evidence versions and actor behind acceptance so later edits cannot rewrite the record. Ordinary milestone acceptance and approval of an agent-created issue serve different purposes.

## Destination routing

The instance has at most one active Rego routing policy for all its projects. The policy selects one pickup destination for each ready issue. Shared and project-specific rules live in the same policy, which receives the project ID on every evaluation.

### Routing contract

| Part | Behavior |
| --- | --- |
| Inputs | Supply a consistent view of the issue and its routing-relevant fields, including `input.project.id`, `input.workflow.id`, `input.state.id`, `input.issue.labels`, and `input.issue.metadata`. Evaluate against an observed issue version, workflow definition revision, and routing program revision. |
| Result | Accept one destination object from `data.shunt.routing.destination`. The `kind` is `agent` with a nonempty ordered `pairs` list of `{"model": ..., "effort": ...}` objects, `external_actor` with an `actor` name, `user` with a `user_id` for a specific user, `any_user` for any eligible user, or `any_actor` for any eligible user or external actor. The agent destination refers to the issue's own project and state. |
| Missing program, pending evaluation, or invalid result | Keep the issue `ready` and expose the applicable routing hold separately. Withhold normal pickup until there is a current, valid result. Expose undefined results, conflicting results, invalid destination objects, and evaluation failures as routing holds. |
| Routed issue | Include the issue in the matching authorized queue. Agent pickup also requires a matching runner profile with consent and available capacity. |

Require the instance owner's direct-user key to install, replace, or remove the policy. Treat the policy as trusted operator code and evaluate it in the Shunt server process without a sandbox. Compile a replacement before activating its revision. Evaluate the program when an issue becomes ready, when a program-visible input changes, and when the program is installed or replaced. Publish a result only if its inputs and revisions are still current. Removing the program withdraws routes for ready issues. When a route changes or becomes unavailable, record the effective queue change in instance activity so subscribers can observe queue entry and exit.

Check the current route in the same transaction as an agent claim or a normal actor action. A valid route identifies which queue may act, and for agents, which model and effort pairs may launch and claim the issue. List order in `pairs` is a launch preference; an existing run using any listed pair can claim. Changing the pair list alone does not revoke an existing claim or break replay of a committed claim receipt. The caller still needs the workflow and key permissions for the action. Recheck the observed route when an actor acts or an agent claims, including when a program edit changes the destination or pair list without changing the issue version. An existing claim keeps its authority until it is released, revoked, or expired. Members can revoke a claim directly. A member or an external actor explicitly authorized for direct issue moves can use a separate audited action to change an issue's workflow or state.

Blocked, parked, quarantined, backlog, and terminal issues stay out of normal pickup queues. Issues in archived projects stay out of both agent and actor work queues. In a paused, unarchived project, authorized actor work remains available. Explicit authorized actions such as approval, backlog activation, resume, and reopening can make an issue ready again. Model and effort belong to the agent run and are chosen at launch from the first routed pair offered by a free profile on the requesting runner.

#### Rego example

Shunt evaluates the complete rule at `data.shunt.routing.destination`. The example uses stable project and state IDs. Keep project-specific rules in the instance policy by matching `input.project.id`. [OPA Rego policy language](https://www.openpolicyagent.org/docs/policy-language)

```rego
package shunt.routing

import rego.v1

destination := {
    "kind": "agent",
    "pairs": [
        {"model": "astra", "effort": "high"},
        {"model": "sol", "effort": "medium"},
    ],
} if {
    input.project.id == "project-shunt"
    input.state.id == "state-implement"
}

destination := {"kind": "any_user"} if {
    input.project.id == "project-shunt"
    input.state.id == "state-check"
    manual_check
}

destination := {"kind": "external_actor", "actor": "ci"} if {
    input.project.id == "project-shunt"
    input.state.id == "state-check"
    not manual_check
}

manual_check if "manual-check" in input.issue.labels
```

This policy gives an instance with several projects one place to express shared rules and project-specific decisions. An issue outside the rules shown here produces no destination and stays on routing hold.

## State agents and issue pickup

A state agent works in one project and one workflow state. It can hold several issues at once and choose whether to work on them directly or delegate to subagents. The agent uses its instructions to decide what to pick up and how to divide the work.

### Model and effort selection

Each agent route lists acceptable pairs in order of preference. Match project and state IDs in the policy to give different queues different choices. To prevent agent pickup for a queue, withhold the agent destination for those issues. This policy governs top-level agent sessions; agents choose their own subagents using their guidance.

### Queue and claims

The runner watches for work routed to agents that its configured agents could claim. When eligible work appears, it can start one or more agents within its limits. A work notification conveys availability. Claims begin when agents themselves select and request specific issues. The CLI presents candidates in FIFO order by default, filtered to issues the run's pair can claim. Agents can choose any claimable issue.

When a runner has a free slot, prefer the oldest launch-eligible issue that no reserved or active run can claim; otherwise choose the oldest covered issue. Break equal waiting times by issue ID across the requesting runner’s eligible scopes. Select the first allowed pair in the issue’s ordered list that a free profile on that runner can serve; never wait for another runner. Reservation gives each run five minutes to make a first claim. Each new successful claim restarts a five-minute quiet period for that run’s compatible work. Neither window delays claims, a receipt replay does not extend it, and neither applies to issues the run could not claim. Recheck eligibility and pacing when reserving, without binding the launch to an issue.

A claim transaction checks that the agent is live, the issue is still ready in the agent’s project and state with a current agent destination whose `pairs` list includes the run's recorded pair, the runner and project permit pickup, the project accepts new work, the runner profile still supports the run’s capability, the runner owner's consent covers the issue, capacity is available, and no claim already exists. Bind the claim to the issue’s state entry and record the observed issue version. Concurrent requests for the same issue can commit only one live claim. A replay of a committed request returns the recorded outcome.

#### Claim outcomes

A claim belongs to one agent run and one issue state entry. Its outcome is final. A subsequent pickup creates a new claim, including after the issue returns to the same workflow state.

| Event | Claim outcome | Effect on the issue |
| --- | --- | --- |
| Claim accepted | Live | The agent can make claim-scoped changes while the claim remains current. |
| Agent takes a valid workflow transition | Released by transition | Enter the destination state and clear consecutive stall strikes. |
| Agent confirms an effective blocker | Released to blocker | Stay in the current state and clear consecutive stall strikes. Recheck eligibility when blockers clear. |
| Another authorized caller transitions the issue | Revoked | End claim authority in the transition transaction. Apply no strike and evaluate the destination state independently. |
| Member revokes the claim | Revoked | End claim authority immediately and keep the current workflow state. Apply no strike and recheck pickup eligibility. |
| Runner owner cancels the agent | Revoked | End authority for each live claim on the canceled run. Apply no strike and recheck pickup eligibility. |
| Agent run exceeds the offline grace period | Expired | End remaining claim authority. Apply no strike and recheck eligibility in the current state. |
| Membership, runner authorization, or issue consent is withdrawn | Revoked | End authority for affected claims. Apply no strike and recheck eligibility. |
| Agent exits with outstanding claims, crashes, or reaches its execution timeout | Stalled | Release every remaining live claim and add one strike to each affected issue. Park any issue that reaches the configured limit. |

Check the claim ID and state entry on each claim-scoped write. Replaying a committed request returns its recorded result without reopening the claim or applying its effects again.

### Runner capabilities and agent launch

A runner advertises configured model and effort pairs through named harness profiles. Each runner advertises a shared cap on concurrent agent runs and a cap per profile. For example, a runner can launch a Codex Implement agent and an Antigravity Implement agent for the same project within those caps. One agent run consumes one runner slot and can hold multiple issue claims.

Record each launch under a durable agent run ID with project, workflow and state, profile, harness, model, effort, runner ID, configured runner name at launch, and owner user ID. The executor fetches launch inputs using the temporary agent credential. The runner can supervise the executor locally or across an execution boundary. [Two-part executor architecture in Tines PR 352](https://github.com/tbuckley/tines/pull/352)

```mermaid
sequenceDiagram
    participant S as Shunt server
    participant R as Runner daemon
    participant A as State agent
    R->>S: Watch eligible work
    S-->>R: Work available
    R->>S: Register agent launch
    R->>A: Launch with scoped credential
    A->>S: Read queue and claim selected issue
    S-->>A: Confirm claim
    A->>S: Transition issue or hand off to blocker
```

Always start the agent at the root of a fresh workspace. Check out every resolved repository at its declared subdirectory and record the exact commits. With no repositories, start in an empty workspace. Do not start the agent if any declared checkout is invalid or cannot be prepared. The agent can reuse that workspace across claims. Guidance can direct the agent’s use of worktrees, branches, pull requests, or subagents. The workflow governs the artifacts and transitions required for each issue.

### Pause and cancel controls

A user can pause and resume their own runners. A member can pause and resume agent pickup for any project in the instance. Persist both settings and check them when advertising available work, admitting an agent launch, and committing a claim. Either pause holds new agent work. Existing claims can finish. Ordinary project edits and authorized actor actions remain available while a project is paused and unarchived. Unarchive a project before resuming its pickup. Resume rechecks current eligibility.

Users can list and cancel agent runs on their own runners. On cancellation, record the acting user, revoke the agent credential, and end its live claims without strikes. Recheck each issue's eligibility in its current workflow state. The runner stops the matching process and acknowledges the stop before reusing that local slot. At fresh daemon startup, a registered runner releases outstanding holds for its settled runs under the same runner key and records an assumed stop separately from a verified stop. Active runs remain charged, and restore holds still require exact reconciliation. Replaying cancellation preserves the recorded outcome.

### Recovery and outcomes

The CLI lets an agent inspect every outstanding claim, its current state, blockers, and available actions. Before a normal exit, the agent checks that it has released every claim and that no ready issue remains that it can claim. Support agents following updates on their claims using the issue activity stream. A revoked claim loses authority immediately, even if the agent observes the change later.

#### Agent run lifecycle

```mermaid
stateDiagram-v2
    state "Offline grace" as Grace
    [*] --> Starting: Register launch
    Starting --> Active: Agent starts
    Starting --> Finished: Launch fails
    Active --> Grace: Lose contact
    Grace --> Active: Reconnect and reconcile
    Grace --> Interrupted: Grace expires
    Active --> Finished: Exit, crash, or timeout
    Starting --> Canceled: Owner cancels
    Active --> Canceled: Owner cancels
    Grace --> Canceled: Owner cancels
    Finished --> [*]
    Interrupted --> [*]
    Canceled --> [*]
```

During the five-minute offline grace period, existing claims stay held unless they are released or revoked. Reconnect before the deadline resumes the same run after reconciliation with the server’s current claim records. If the deadline passes, mark the run interrupted, revoke its credential, and expire only its remaining live claims. A runner restart keeps active work charged; the server assumes already-settled executions have stopped when a fresh daemon starts with the same runner key. Stream reconnects within an existing daemon do not release the holds. A confirmed crash or execution timeout ends the run and counts as a stall for every claim still live when Shunt settles it.

For example, an agent disconnects while holding three issues. An external transition of the first issue immediately revokes that claim. If the agent reconnects in time, it resumes with the other two claims, provided they are still live. If the grace period expires, those two claims expire without strikes and Shunt rechecks their eligibility. The first claim stays revoked and the transitioned issue stays in its destination state.

Honor reported runner backoff before launching more work. When an execution fails before its first claim, back off the runner profile for 30, 60, 120, 240, then at most 300 seconds. This includes an executor-reported launch failure or interruption. Keep this backoff in server memory across runner reconnects; a server restart clears it. After a cooldown, reserve at most one run on the profile until it claims or settles. A successful claim clears the profile’s failure count. A clean exit without a claim does not count as failure. Backoff does not add strikes, revoke claims, or prevent other profiles and runners from taking the issue. Resuming a parked issue restores ordinary eligibility checks.

Sequence logs per agent run and persist each terminal report once. Keep claim outcomes after the process exits. An operator can inspect the runner, model, effort, held and released issues, logs, outcome, and retry state through the CLI.

## Versioned writes and activity streams

A mutation normally declares the base version of the resource it intends to change. The server checks it in the write transaction. If it is stale, return a conflict with enough information to fetch current state. The caller decides whether its reasoning still holds. In particular, a CI check for one commit cannot advance an issue whose pull request changed in the meantime.

| Operation | Concurrency and visibility |
| --- | --- |
| Transition, approve, or attach evidence | Check the base version. A committed issue change advances its version, including changes to comments, artifacts, and effective blocked status. |
| Append a comment, change a label, or edit issue text | Check a supplied base version. If the caller omits it, apply the write to the current issue. A committed change still advances the version and records activity. |
| Add or remove a relation | Use version-free set semantics. An already present addition or already absent removal succeeds silently. Actual changes still pass graph and authority checks. Prefer to advance both endpoint versions and commit one event referencing both. |
| Change a related issue | Each issue has its own version. If a change makes another issue blocked or unblocked, advance that affected issue and include it in notifications. Unrelated edits to a neighbor’s description do not propagate. |

An explicit blind append skips a concurrency check. Replay protection addresses a different question: did the server already commit this request? Provide deduplication for retryable creates, appends, uploads, and terminal reports so a lost response does not duplicate work. Other append operations may acquire a blind form when their callers have the same need.

### What enters the log

Give each committed, user-visible instance change a sequence number and timestamp in that instance’s log. The event names affected resource types and IDs, including deletions, and one or more change kinds such as `blocking_relations_added`. Consumers fetch current state for values. Include the acting key’s record ID, workflow state, state actor, agent run ID, and claim ID when applicable. Transition events retain both endpoints and the action. The key record identifies its owner and applicable actor. Never include bearer secrets in an event.

Routine heartbeats and work-availability notifications are silent. Changes to effective queue membership, claims, releases, revocations, project pauses, archive changes, and agent-authored changes produce activity. Repeated evaluations that leave membership unchanged are silent. Visible changes to a top-level runner’s availability, pause setting, or capabilities belong in the owner’s private log. Consumers maintain a separate cursor for each instance and private user log they can read. Sequences from different logs cannot be compared.

### Subscriptions and resynchronization

The CLI and API support forward subscriptions filtered by issue state, routing destination or authorized actor queue, agent claim, or change kind. For a query over issues, report entry, updates while an issue still matches, and exit when it leaves. Evaluate membership before and after the change so an actor learns when to stop watching an issue. Include an affected dependent in the result even when the original mutation targeted its last blocker.

Clients can start at a sequence or timestamp, request a snapshot, or follow events alone. A requested snapshot contains issues matching the query **now**, including on resync from an older cursor. Bind the snapshot to a high-water sequence and deliver later changes without a gap. Distinguish any requested historical replay from the forward tail so a client cannot apply old notifications as newer snapshot state. Change-kind filters can also request a snapshot. An explicit cursor older than retained history returns an error. The client can then request a fresh snapshot. Tines’s newest-first events listing remains a reference for attribution; Shunt’s durable forward cursor is a new contract. [Tines events endpoint](https://github.com/tbuckley/tines/blob/264c86dcd2577924be4fa5e50ca231be18f036c4/apps/web/src/routes/api/v1/events/%2Bserver.ts#L44-L103)

## Execution inputs, evidence, and usage

### Guidance and journals

Context comprises prompts, skills, repository declarations, and plain environment settings. Resolve it for an agent's project and workflow state. Put issue-specific instructions, references, and evidence on the issue. Validate repository destinations and skill paths before execution.

| Scope | Applies to | Who can edit |
| --- | --- | --- |
| `global` | Every project and state in the instance | Any member |
| `global + state` | The same shared workflow state in every project using it | Any member |
| `project` | Every state in one project | Any member or an external actor explicitly authorized for that project and action |
| `project + state` | One shared workflow state in one project | Any member or an external actor explicitly authorized for that project and action |

Apply the layers in the order shown. Match projects and states by stable ID. Concatenate matching prompt items. For a skill, repository, or environment setting with the same name, the last matching entry replaces the whole value. Use item position and stable ID for deterministic ordering within a scope. Show the resolved items and their source scopes and revisions when inspecting an agent's context.

At agent admission, record the database launch timestamp and current instance activity sequence with the workflow revision, model, and effort. For each ordinary context item, select its latest committed revision at or before that sequence. Resolve the matching scopes from those revisions and omit deleted items. Record context edits and deletions as revisions in the same transaction as the corresponding activity event. Fetch skills and launch inputs within the agent's project and state authority using the same cutoff. Keep launch instructions bounded, report omitted material, and hold launch if required instructions exceed the supported bound.

Each project and state pair can have its own journal. Agents read and edit the live journal for their own pair. Append atomically even on first creation, retain versions, and guard rewrites with the observed version. Members and explicitly authorized external actors can maintain the journal.

### Versioned artifacts

Support named text, links, pull request references, individual files, and folder snapshots. Each issue keeps one history per artifact name, numbered from 1 across all kinds. Each version also has an immutable UUID used for workflow evidence. File versions reference content hashes and folder versions reference complete manifests. Uploading or reaffirming an artifact leaves the workflow state unchanged. An integration can attach files, text, links and pull request references on issues currently routed to it in granted projects. Folder uploads also require `attach-artifacts`. Check that authority again before publication. The folder capability does not grant off-route reads or reaffirmation.

Bound uploads, reject paths that escape the artifact directory, and validate manifests before publication. Commit the artifact version and issue update only after all referenced content is durable. A failed folder upload leaves the previous version usable. Export HTML as artifact data. The serving path must not turn uploaded content into a hosted site.

#### Artifact gates

Each transition can require one or more named artifacts, with an optional kind and content-type prefix where applicable. For each requirement, use the current version of the matching artifact. A version is fresh for that transition if it was attached or reaffirmed during the issue's current state visit. Reaffirming appends a fresh version that reuses the current version's content. A return to a state starts a new visit, so the previous visit's evidence must be attached or reaffirmed again. A CI actor still checks the current commit.

The CLI and API show each requirement and its status before the action: satisfied, missing, type mismatch, or stale. When a requirement is unmet, return the same details and the action needed to satisfy it. The caller attaches or reaffirms evidence, then requests the named workflow action using the observed issue version.

Validate all gates in the transaction that advances the issue. Record the exact immutable versions that satisfied the gates and the actor who took the action. Preserve those versions and their bytes for authorized historical reads after replacement or deletion. In the broader design, members using a direct-user key and external actors with an explicit direct-move grant use the same `shunt issue move` command and `POST /v1/projects/{project}/issues/{id}/move` endpoint to change an issue's workflow or state. Check the observed issue version, validate the destination against the current workflow definition, start a new state entry when the workflow or state changes, and revoke any old claim in the same transaction. Record the acting identity and stable key audit ID at the time of the move. Keep bearer material out of the audit record and preserve attribution after grant or key changes. Direct moves bypass ordinary workflow gates. All normal named transitions enforce their gates. [Tines artifact gates](https://github.com/tbuckley/tines/blob/264c86dcd2577924be4fa5e50ca231be18f036c4/specs/artifacts/SPEC.md#L218)

### Raw usage and run history

Store supplied usage from the first run-record implementation. Capture input, output, cache-read, and cache-write counts as nullable values alongside the bounded original report, reported model, requested model and effort, reporter, and measurement scope. Distinguish agent-run totals, any explicitly issue-attributed evidence, and cumulative provider totals. Preserve supplied effort evidence, including a harness reporting that it could not apply the requested effort. Keep provider and measurement provenance with the report.

Count an accepted terminal report once. Failed runs may report usage, interrupted runs may have none, and an invalid optional counter must not prevent settlement. Represent unknown values explicitly. A command-only executor need not invent token counts. Support per-run inspection and project/time-window export. Keeping measurements and normalization provenance allows a later valuation against a specified rate set without rewriting history. Pricing tools are independent of bringing Shunt into service.

## Operator interfaces

The CLI should be sufficient to operate a self-hosted deployment. Use machine-readable results with stable IDs for automation and concise human-readable output for interactive use. The command groups below describe the broader product. Use the first-release gates to determine which commands are required for the first release.

| CLI area | Operations an operator or integration needs |
| --- | --- |
| Instances and identities | Select instance, grant access, create, rotate, and revoke keys, configure integration scope and capabilities, register and pause or resume owned runners, manage the instance Rego policy, inspect own activity. |
| Projects and workflows | Use `shunt project` to create, inspect, update, pause, resume, archive, and unarchive projects. Select the default shared workflow at creation or change it later. Create and inspect instance workflows and update their definitions at an observed revision. Manage context records and inspect an issue’s valid next transitions. |
| Issues | Create, search and filter, edit at an observed version, comment, link, opt runners in/out, inspect blockers, approve/reject quarantine, transition, change workflow or state directly with authorization, and revoke a claim. |
| Evidence | Append or inspect journals, upload/download artifact versions and folders, reaffirm evidence, inspect gate preflight, inspect launch guidance according to authority. |
| State agents and claims | List claimable issues and outstanding claims, request a claim, hand it off to blockers, inspect destinations and holds, resume eligible work, list and cancel owned agent runs, and inspect agent history and usage. |
| Sync and maintenance | Snapshot or follow a filtered stream, resume by cursor, extract usage and run history, back up and restore, and inspect or release the restore dispatch hold. |

Report holds in terms an operator can act on: pending approval, an open dependency, the routed destination, a missing routing program or a pending or failed evaluation, absent consent, no runner with a free slot matching a routed pair, a paused runner or project, an archived project, an existing claim, or retry parking. For a refused archive, report whether pickup must be paused or an active claim, pending reservation, running agent, or verified-stop hold remains. Protect other users’ private runner details while explaining why the caller’s work is waiting.

## Tines features outside Shunt’s scope

This register defines the product boundary. Keep it current when adopting a Tines feature or replacing it with a Shunt behavior. Instance sharing, project and state agents, and subscribable activity are explicit additions to the earlier self-hosted scope.

| Area | Outside Shunt | Supported boundary |
| --- | --- | --- |
| Hosted execution | Managed runner fleets, server-managed runner installation, upgrades, or provider accounts | Users operate their runners and executors. |
| Session continuation | Provider-session resume, retained workspaces for continuing an earlier attempt | Checkout at agent launch, reusable across that agent’s claims, with durable issue history and reconnect. |
| Run authority | Project-scoped and workspace-wide administrative runs | Project-scoped agent identity, claim-scoped issue updates, and limited project-wide actions. |
| Execution and model selection | Manual issue dispatch, per-issue runner pins, fixed harness types, and server-enforced agent claim ordering | The routing program ranks model and effort pairs for an issue; runner profiles advertise available pairs. Agents choose which eligible issues to claim. |
| User and organization product | Organizations, invitation workflows, configurable member roles and per-project member grants, interactive browser accounts/sessions, OAuth/SSO, collaborative issue transfer | Direct-user and named integration keys, instance access grants, issue-level runner consent, and limited key capabilities. |
| Publication and distribution | Workflow marketplace, marketplace publication and moderation, hosted libraries, hosted package installation, built-in project starters | Manage named workflows and context records through Shunt’s API. |
| Issue scheduling | Built-in recurring issue creation, schedule management, and manual schedule triggers | An external scheduler can create ordinary issues and take authorized workflow actions through the API. |
| Context | Private guidance libraries and selective sharing, issue- or label-scoped context, managed environment secrets | Instance and project context, with optional workflow state scoping and plain environment settings. |
| Automation frameworks | General trigger/action engine, context-inheritance graphs, generic bulk orchestration, separate epic/subtask hierarchy | Declarative workflows, direct context matching, issue relations, destination routing, state agents, and external actors. |
| Interfaces and integrations | Bundled web UI, server-side GitHub integration, mandatory compatibility with the existing CLI, MCP adapter, runner wire API, or harness-specific prompt format | Native Shunt CLI/API. Bespoke clients and CI watchers can live outside the server. |
| Hosting and infrastructure | Public HTML artifact hosting, Cloudflare-specific infrastructure, distributed control plane | Self-hosted Rust server, local databases, downloadable evidence. |
| Agent internals | Shunt-managed subagents, branching, worktrees, and pull request layouts | Agent instructions and workspace context, with workflow transitions and artifact checks. |
| Concurrency quotas | User-wide concurrency caps and per-state user quotas | Each runner advertises its own concurrent agent-run cap. |
| Workflow reporting | Built-in stage-flow reports, such as queue wait, time in state, or send-back rates | External clients can derive reports from instance activity and run history. |
| Commercial features | Billing, subscriptions, invoicing, multi-tenant budget allocation, comprehensive pricing catalogues, advanced cost analytics | Raw usage evidence and export. Retry limits and backoff remain operational controls. |

## Implementation and acceptance

### First end-to-end milestone

Start with one instance, project, one active workflow state, a Rego policy that always returns the agent destination, a runner, an executor, and one routed model and effort pair supported by the runner. Use SQLite from the first test. A deterministic local command can stand in for the harness while exercising the actual availability stream, agent launch, claim, and release APIs.

1. Start the Rust server and connect a runner with a model and effort pair the policy routes to. Create an issue through the CLI and observe that eligible work wakes the runner.

2. Launch the agent and inspect its persisted identity. Have the process fetch its launch inputs and claim the issue through the ordinary API.

3. Verify a repository fixture in its declared checkout, emit a known log marker, and transition the issue. Retrieve the marker, claim outcome, and agent result through the CLI.

4. Replay the claim request, a log chunk, and the finish request after reconnecting. Verify one claim, one transition, and one terminal agent result. Restart the server and retrieve the same records.

5. Supply a usage fixture separately from the command. Verify missing counters, failed-run evidence, and replayed reports.

### First-release acceptance

Rehearse the complete path in the configured project from an installed Shunt binary. Follow an issue from creation through agent pickup, an externally routed check, and acceptance.

| Gate | Observable acceptance |
| --- | --- |
| Workflow and execution | Run a supported harness using an allowed pair and declared repository context. One agent claims two issues, advances one and hands the other off to an effective blocker. Verify that an agent can read and comment on issues with or without an active claim and that an issue it creates begins quarantined. Inspect the launch inputs, repository revision, agent attribution, claim outcomes, logs, and any supplied usage. |
| Destination routing | Verify that ready issues enter no pickup queue before a program is installed. Install a Rego policy that routes two issues in the same active state to an agent and to an actor. Change a routing input and verify queue exit and entry, stale action rejection, and preservation of live claims. Exercise missing or invalid results and verify blocked and parked issues enter neither queue. |
| Scoped actor and evidence | An authorized actor follows its issue or queue, reconnects from a cursor, and takes a configured action at the version it inspected. Reject stale writes, actor-name mismatches, and actions outside the granted scope. Verify that a runner key cannot edit issues. Show missing and stale gates in preflight, then reaffirm evidence and advance. Verify that the transition records the matching versions and those bytes stay retrievable after replacement or deletion. |
| Owner direct move | Use `shunt issue move` between distinct backlog, active, and terminal states. Check the observed issue version and use the current workflow definitions. Verify the audited move, revocation of the exact live claim without a strike, and blocker updates across the terminal boundary. Confirm that the move cannot bypass proposal approval and that an external actor without direct-move authority cannot take this action. |
| Revocation and recovery | After an owner direct move revokes a claim, move the issue back to its former state. Verify that the old claim stays revoked and stale writes fail. Reconnect around claim and finish requests and recover one outcome per request. Verify expiry after the offline grace period. Confirm that a crash with three live claims adds exactly one strike to each issue. |
| Execution controls | Pause project pickup and verify that it holds new work while existing claims can finish. Resume and check current eligibility. Revoke one claim without stopping the agent. Cancel an owned agent and verify every remaining claim ends without a strike. Verify that the slot stays held until the supervising runner confirms that the matching process has stopped. |
| Held restore | Back up and restore the project. Verify the issue, artifact and run history, and restart with dispatch held. Reconcile outstanding agent runs and claims before the owner confirms the source is fenced and releases the hold. Resume work in the restored project. |

Review new storage and domain changes for dependencies on globally unique issue numbers or an implicit singleton project. Use focused fixtures to verify that references use opaque issue IDs and that numerical lookups and cursors stay in the single-project adapter. When adding project-aware storage, verify on a fresh schema that each project can have issue 1 and that scoped reads and writes select only the intended project. Verify that an issue-list cursor from another project is rejected even when its numeric bounds match. The release rehearsal uses the single configured project.

### Later delivery gates

The following gates retain the broader roadmap, including operation with multiple projects, sharing, and isolation across instances.

| Gate | Observable acceptance |
| --- | --- |
| Scoped external direct moves | Grant an external actor direct-move authority for an explicit scope. Use the same command and API as owner direct moves. Reject moves outside the grant and preserve event-time actor and key attribution after a grant or key changes. |
| Identity and execution access | Pause and resume an owned runner and verify that its pause holds new work while existing claims can finish. Withdraw membership, runner authorization, or issue consent and verify that affected claims lose authority without strikes. Verify that integration keys cannot change personal runner consent. |
| Controlled repository work | Use an actual harness to complete a small repository change. Inspect the prompt snapshot, repository revision, logs, evidence, and supplied usage. Test revocation and rejection of stale writes. |
| Parallel and delegated work | Two users share an instance and run different models on approved prerequisites. Verify a member can edit issues and context in either project and update a shared workflow. Verify membership, routing policy, and restore-hold controls require the instance owner. Exercise consent defaults, quarantine, rejection, a confirmed handoff, and a stall. Keep different instances’ work and private user logs isolated. |
| Model and effort routing | Run agents with different routed pairs in the same queue. Change the policy, verify a removed pair cannot launch or claim, and let existing claims finish. Exercise concurrent claims and runner capacity limits. |
| Integration and recovery | A CI actor subscribes, disconnects, resynchronizes, and advances only the current PR version. Kill and restart a runner around agent launch and claim responses. Verify reconciliation, credential revocation, and claim expiry. |
| Self-development | Execute, verify, and accept a small change to Shunt through Shunt. Deployment of the new server build stays under operator control. |
| Multi-project workflow rehearsals | Use one named instance workflow in two projects. Verify that a definition edit applies in both projects, while the routing policy can make different choices by project and each project keeps its own context. Verify that deletion is rejected while live references remain across projects, including a project default and current issue states. Clear the references, delete the unused definition or state, and verify historical records remain readable. Verify project-local numbering, scoped queries, and authorized cross-project relations. Pause pickup for one project during execution. Verify that archive is refused while its agent is active and again after the run settles but before verified stop. Verify that a stop report for a different execution leaves archive blocked. Verify that archive succeeds after the runner reports verified stop for the matching execution. Verify that archived work remains readable and rejects writes. Unarchive the project and verify that writes return while pickup stays paused until explicit resume. Rehearse decomposition, explicit backlog activation, external assessment on an ordinary issue, and acceptance. Separately rehearse implementation, checks, review, rework, and merge with versioned evidence and state-specific agents. Rework requires a fresh claim. |
| Multi-project and instance restore | Restore a validated backup with dispatch held. Preserve separate project and instance histories and their access boundaries. Reconcile agent runs and claims, confirm the original deployment is fenced, and resume both project workflows. |

### Verification

Test dependency resolution, actor targeting, routing validity and freshness, consent, claim eligibility, retry classification, and event filter membership independently of transport. Run database and protocol tests for simultaneous claims, opposing graph edits, first journal append, lost responses, partial uploads, stale credentials, and races between a gate check and artifact replacement, pickup and pause, or claim completion and cancellation. Use the Rust binaries for availability, launch, claim, release, recovery, and restore tests. Verify that the restore hold survives a restart with an eligible runner connected. Time-controlled tests cover the offline grace period, backoff, and a backward clock adjustment.

Reject an agent-created child after its parent’s blocker handoff. The parent subscriber observes unblocking, its version advances, and the recorded handoff still counts. Race two agents for the same issue and verify exactly one claim succeeds. Revoke a claim with a workflow transition, return the issue to the same state, then prove a fresh claim works and the old one cannot authorize writes. Disconnect an agent holding three claims and transition one issue during the grace period. Test both timely reconnect and expiry. Verify the transitioned claim stays revoked and that expiry applies no strike to either remaining issue. Change shared state context after an agent launches. Verify that the agent resolves the earlier revision, a later launch resolves the new one, and each project can override the shared item independently. Change the project default workflow and verify only new issues use it. Move an existing claimed issue to another workflow and state, then verify its old claim loses authority and an actor without the direct-move grant cannot bypass the workflow.

## Deployment, backup, and restore

Run one server against a local data volume with an exclusive application lock. Use foreign keys, durable transactions, a versioned schema, bounded uploads and logs, and health/readiness reporting. Keep bearer values and repository credentials out of ordinary read responses and diagnostics. A database or disk failure must not produce a successful write acknowledgement. Runner deployments control sandboxing and the credentials available to their harnesses.

Provide an offline backup operation that captures the instance database and all referenced immutable blobs consistently. As the registry and multiple instance databases are introduced, include them in the consistent backup. Write a manifest of versions and hashes.

Restore in isolation with a persistent dispatch hold. Across restarts, the hold blocks new agent launches, claims, and agent-authored issue mutations. Accept exact recovery reports for known runs. Verify references, instance access, cursors, and artifact bytes. Before releasing the hold, reconcile active agent runs and claims, revoke old agent credentials, and require the owner to confirm the original deployment is fenced. See [Backup and restore](https://github.com/dstoc/shunt/blob/main/docs/guides/backup-and-restore.md).

## Deferred design

### Bulk transfer and cutover tooling

Defer dedicated bulk import and export for projects, workflow definitions, and context. Also defer dedicated tools for importing data and cutting over from another control plane. Standard authenticated APIs support operations on individual records. Shunt backup and restore and extraction of usage and run history remain in scope.

For future imports, select only the requested projects and their dependency/context closure. Preserve project-local references, workflow definitions and state, labels, links, comments, journals, artifact versions and hashes, run history, and available raw usage. Record source identifiers and gaps. Imported runs are historical. Re-provision keys, assign instance ownership, and translate model configuration and project-scoped tasks into destination routing, runner profiles, and external actors. Report unsupported features and unresolved dependencies before activation.

Trial the import with dispatch held and automated integrations paused. At cutover, stop source dispatch and any automated triggers, drain or stop live work, freeze source writes, import the final consistent dataset, and compare counts, graph references, state, effective context, evidence hashes, and usage. Validate credentials and reconnect runners before enabling the new instance. Verify both project workflows on Shunt after cutover. Rollback must account for any external work already performed and prevent both deployments from triggering the same recurring work.

## Open implementation choices

Choose the Rust Rego evaluator and define how to bound evaluation cost. A shallow-clone setting in repository context, blind writes for append operations beyond comments, exact stream framing, and activity retention duration also remain open. The issue activity API provides the basis for claim updates. Delivery through a background CLI subscription or an MCP integration can be chosen separately.

The reviewed Tines revisions are optional references for engineering lessons. The split-executor PR illustrates process separation. Shunt defines its own agent launch and claim protocol. [Tines](https://github.com/tbuckley/tines/tree/264c86dcd2577924be4fa5e50ca231be18f036c4) · [tines-runner-rs](https://github.com/dstoc/tines-runner-rs/tree/5e94dbc870378c1de3d73659789b1d7130f483f0)
