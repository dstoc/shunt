# Proposal: Shunt

Shunt is a self-hosted work orchestrator written in Rust. An issue carries the work across people, external programs, and agent runs. Its workflow says which decisions are valid. Each instance decides what models suit its work, and users decide where their runners may be used. Operators and integrations use the same Shunt API, with a CLI as the primary human interface.

## Motivation and product boundary

Consider an engineer breaking an issue into three prerequisites. The prerequisites can enter the same Implement state with different labels and use different models. Their parent can wait for them. A supervisor can inspect the proposed work before any child consumes runner capacity. Later, a GitHub integration can advance a child when CI passes. The engineer should be able to reconstruct all of this from the CLI after the original run and its workspace are gone.

Shunt is a greenfield project. This proposal defines first-release acceptance and the broader product requirements. Use Shunt’s goals to resolve open questions. The pinned Tines sources provide engineering examples. Early Shunt contracts, schemas, and commands can change when a better design serves these goals. Update their callers, tests, and documentation together and remove superseded paths. Before 1.0.0, initialize the current database schema and require that schema for backup and restore. Keep incompatible databases untouched. [Lessons from Tines](tines-lessons.md)

The current scope includes ordinary issue creation and authorized workflow actions by people and external actors. [Built-in issue schedules](#built-in-issue-schedules) and [bulk transfer and cutover tooling](#bulk-transfer-and-cutover-tooling) are deferred.

### First-release scope

The first release serves one owner and one configured project in a self-hosted instance. The owner operates the runner and can authorize an external actor to participate in the project's workflow. [First-release acceptance](#first-release-acceptance) defines the release gates. Multiple projects, instance sharing with other users, and operation across instances remain [later delivery gates](#later-delivery-gates). The architecture and logical records below describe the broader design.

### The Shunt manifesto

See the [Shunt manifesto](../manifesto.md) for the project principles.

## Architecture and storage

Build the server, CLI, runner daemon, and executor in Rust. The server owns dispatch, authorization, claims, and durable state. The CLI is an API client. A runner keeps an outbound connection to the server and supervises executors locally or across an execution boundary. Each executor prepares a workspace and starts a harness. A user can move execution into a container or onto a different host without changing workflow definitions. The executor may be a subcommand of the runner binary.

```mermaid
flowchart TD
    CLI["Shunt CLI"] --> API["Shunt server"]
    Actor["External actor"] --> API
    API --> Registry["Registry and private user logs"]
    API --> Instance["Instance database and artifacts"]
    API -->|Assignment stream| Runner["Runner daemon"]
    Runner -->|Delegate run| Executor["Executor"]
    Executor -->|Run API| API
    Executor --> Harness["Harness in fresh workspace"]
```

Use a single server deployment and local SQLite databases. A practical Rust stack is Tokio and Axum for transport, Serde for contracts, rusqlite for persistence, and Clap for the CLI. Keep domain operations shared across API entry points. Separate process supervision and harness adapters from the server. A broker, independent scheduler service, and network filesystem are unnecessary for this deployment.

### Logical schema

The registry answers who owns a resource, who can access an instance, and which runners are connected. An instance database answers what happened to the work. Stable opaque identifiers connect these boundaries. Project-local issue numbers remain convenient for people. The following logical records and constraints describe the broader design. The first release implements the records it needs for one owner and one project.

| Store | Records | Important relationships and invariants |
| --- | --- | --- |
| Registry | Users, instances, grants, keys, actor permissions, runners, capabilities | One owner per key, runner, and instance. Record whether an instance has ever been shared. Store key identity separately from bearer material. |
| Private user log | Sequence, timestamp, change kinds, resource references | One sequence per user. Top-level changes are readable only in that user’s authorized context. Sharing an instance does not expose this log to another member. |
| Instance definitions | Projects, named workflows, states, named transitions, context and routing policy revisions | Each workflow has one current definition. Stable state IDs survive display-name changes. One current routing program per instance. Instance-wide context is the least specific scope. |
| Instance work | Issues, labels, metadata, per-issue user consent, links, comments, review decisions | Unique issue number within project. Store the workflow identity, current state ID, issue version, and identity of the run that created a proposed issue. Validate link endpoints within the instance. |
| Execution | Runs, live claim, assignment, launch inputs, blocker handoff, sequenced logs, result and usage | One run is one attempt. At most one live execution claim per issue. Preserve the chosen runner, model, and effort for that attempt. |
| Evidence | Context versions, journals, artifact versions and manifests | Immutable evidence references and ordered versions. |
| Instance activity | Sequence, timestamp, actor key ID, resource IDs, change kinds, issue state and run attribution | Persist the mutation and its event together. A single mutation can identify several affected issues. |

Keep artifact bytes in instance-owned, content-addressed storage. Stage and verify bytes before committing references. Use foreign keys, uniqueness constraints, short write transactions, and an explicit schema version. Claiming work commits the run, its assignment and the instance activity event before delivery. Deployment-wide checks such as runner capacity must account for assignments across instances: serialize reservations for a runner, recheck instance eligibility at claim time, and rebuild outstanding reservations from durable claims on restart. A partial failure must never deliver an assignment whose claim failed to commit.

## Users, keys, and execution consent

Users own instances, runners, and named keys. In the later sharing design, an owner can grant other users access to an instance. A runner inherits its owner’s instance access and issue opt-ins. A user with instance access may offer their runners to any issue there. The dispatcher intersects that consent with policy output, capacity, and runner capabilities. There is no second runner allow-list attached to an issue.

| Issue creation | Initial consent for the creator’s runners |
| --- | --- |
| Nonterminal issue in a shared instance, direct-user key | Opted in by default. The creator can opt out. |
| Nonterminal issue in a shared instance, integration or run key | Opted out until the owner personally opts in with a direct-user key. |
| Nonterminal issue in a never-shared instance | Opted in by default. Runner-created issues still require supervisor review. |
| Issue created done | Record no execution-consent choice. |

A direct-user key represents its owner’s personal decisions, including spending their runner resources. A user creates named keys to give to integrations. The proposed key permissions identify which external actors a key can represent and whether it can approve quarantined work. An integration cannot acquire the owner’s personal consent by knowing the owner’s name. Supervisor approval and runner consent are independent decisions. [Tines shared-project consent](https://github.com/tbuckley/tines/blob/264c86dcd2577924be4fa5e50ca231be18f036c4/docs/shared-projects.md)

Every run operates on an assigned issue. Its temporary key can read the launch material, report work, make permitted issue-scoped modifications, take any valid transition from that issue’s current state, create issues, and change blocking relations involving the assigned issue or an issue that run created. Its authority ends with the run. Project-wide assessment, triage, and bulk decisions belong to separately authorized external actors. Keep long-lived user and runner credentials out of executor environments. Recheck authority when committing mutations, including late executor reports.

## Issues and workflows

Support project-local issue references, search, labels, descriptions, and comment corrections. The broader project design includes defaults and archive/unarchive. Authorized callers use ordinary APIs to create, inspect, and update project and context records.

When adding project-aware storage or operations, resolve the project at the boundary and pass its explicit ID through those operations. Scope project-owned queries and issue-number allocation to that ID. The first release uses the single-project adapter described below. Keep project switching, cross-project relations, and multi-project administration for the broader project work.

The current single-project adapter uses `issues.number INTEGER PRIMARY KEY` and a two-number issue-list seek cursor. Keep allocation, lookup by number, and cursor handling confined to that adapter. New comments, exports, and links use the stable opaque `issues.id` for identity, as runs, relationships, and activity already do. They can also display the project-local issue number. When adding multiple projects, backfill the default project without changing issue IDs or their history. Allocate numbers and scope cursors per project, so a second project can have its own issue 1.

A project can have several named workflows. Issues refer to the workflow identity and current state ID. Authorized callers can create and inspect a workflow and update its current definition in place. An edit supplies the observed definition revision. Reject a stale edit or an edit that removes a state occupied by an issue. Keep the local startup path for installing a definition with `shunt serve --workflow-definition PATH`. [Tines workflow definitions](https://github.com/tbuckley/tines/blob/264c86dcd2577924be4fa5e50ca231be18f036c4/apps/web/src/lib/server/api/workflows.ts)

States and transitions have stable IDs and named actions. Support backlog, active work, waits for external actors, terminal states, rework, and explicit reopening. An Obsolete state can retire work. Preserve the recorded interpretation of past transitions and run results when the current definition changes.

Every configured action uses the issue version and current definition revision observed by the caller. Check both in the transaction that checks the current state entry, actor authority, and action requirements. If either observation is stale, the caller must inspect the current issue and definition before deciding again.

### Workflow state and effective status

The configured workflow state answers “where is this work?” The issue’s meta-state answers “what can happen now?” An issue in Implement may be running, blocked, ready for routing, or waiting for an eligible runner. A wait for an external actor can be the initial workflow state. Unblocking a backlog issue leaves it in backlog. Unblocking an eligible active issue lets routing resume.

A quarantined issue always displays `quarantined`. Outside quarantine, an issue with an executing run displays `running` even if a blocker appears. The blocker takes effect immediately and the issue version advances. Once the run ends, an effective blocker yields `blocked`. Record process status, workflow progress, and effective issue status separately so a failed process, a stalled run, and a blocked issue can each be diagnosed.

### Dependencies, supervisor review, and handoff

Support blocking and duplicate relations, including cross-project links inside an instance where authorized. Create an issue and its initial links atomically. Evaluate each direct blocker using the effective completion of its canonical issue. Follow duplicate chains to find that issue. Validate new links against cycles and self-dependencies, and expose which prerequisite holds work. An issue’s other fields do not inherit the state or version of every issue reachable from it.

Every issue created with a run key begins in quarantine across all instances and workflows. Remember the requested destination state, falling back to the workflow’s initial state. A supervisor approves the issue for entry into that state. A proposed child can block a parent as soon as the relation is added. Rejection clears its blocking effect immediately. If it was the last effective blocker, advance the parent’s version and notify subscribers watching the parent. A parent in quarantine continues to show quarantine regardless of its own dependencies.

A runner can explicitly hand its issue off to effective blockers before finishing. Persist the confirmation against the run. A confirmed handoff counts as progress even if all blockers clear a moment later. An ordinary completed run with neither a valid transition by its own run key nor a confirmed handoff is stalled, including when someone else transitioned the issue or a blocker remains. This preserves the reason the run ended independently of the issue’s state at settlement.

### External actors and acceptance

A wait state can target any eligible actor, any human, a named user, or a named external actor. A person using the CLI, a ChatGPT Dot, and a CI watcher can all participate without registering as runners. An actor subscribes to its authorized issue query, reads current state, and takes a valid transition with its own key. For a Check state, the watcher reads the linked pull request, checks CI, and submits the transition against the issue version it inspected. A changed PR reference forces a new decision.

Represent acceptance milestones as ordinary issues with criteria, prerequisites, evidence, and an ordinary workflow state assigned to an external actor. Accept and Reopen are named transitions. Preserve the evidence versions and actor behind acceptance so later edits cannot rewrite the record. Ordinary milestone acceptance and approval of a runner-created issue serve different purposes.

## Routing and dispatch

Each instance has one replaceable policy for choosing acceptable model and effort pairs. An operator can encode a requirement once, for example that a deep-review label selects high effort only in Review. A parent can consequently create several proposed blockers with different labels or metadata, all using the same workflow. Users express intent through issue data. Model-specific workflow copies and a direct model override on each issue are unnecessary.

### Policy contract

| Part | Behavior |
| --- | --- |
| Input | A consistent view of the issue, workflow state, labels and metadata, and relevant runner configuration, capabilities, availability, and load. Runner visibility follows the instance’s access boundary. The reason a runner went offline is immaterial. |
| Output | A nonempty set of acceptable model and effort pairs. All members have equal standing. The policy can choose a model for which capacity is currently zero. |
| Valid result with capacity | The dispatcher chooses a compatible pair and consenting runner based on availability and load. Recheck policy freshness, consent, capacity, blockers, and claim ownership before committing. |
| Valid result without capacity | Keep the issue waiting. A matching runner’s return can make it dispatchable. |
| Empty, invalid, or failed result | Surface a routing error on the issue and hold dispatch. Do not silently substitute a model. |

Queue evaluation when an issue becomes ready, and again when a policy-visible input changes for an affected ready issue. Replacing the policy queues all ready issues in that instance, including those waiting for a runner. Changes may coalesce while the issue is `ready-awaiting-routing`. An evaluator can tag its work with input and policy revisions, discarding a stale result before assignment. Evaluation and reevaluation generate no activity events.

Entering Assigned commits a specific runner, model, and effort and generates a run event. That assignment is frozen through launch. Retry keeps the prior model and effort when the routing decision is unchanged. Reevaluate relevant changes before assigning a new attempt. The owner supplies or authorizes Rego source and Shunt treats it as trusted. The server evaluates it in process outside the Store lock. [Gantry](https://github.com/dstoc/gantry) · [Tines routing example](https://github.com/tbuckley/tines/blob/264c86dcd2577924be4fa5e50ca231be18f036c4/apps/web/src/lib/server/api/routing.ts)

```mermaid
flowchart TD
    Ready["Ready or routing input changed"] --> Eval["Evaluate instance policy"]
    Eval -->|Invalid or empty| Error["Hold with routing error"]
    Eval -->|Valid options| Match{"Eligible runner has capacity?"}
    Match -->|No| Wait["Wait for availability"]
    Wait -->|Capacity changes| Eval
    Match -->|Yes| Claim["Recheck and commit assignment"]
    Claim --> Stream["Stream to chosen runner"]
```

### Runner capabilities and the executor handoff

A runner discovers available models and efforts through its installed harnesses. It advertises capabilities on connection and sends updates when they change. One runner can run several harnesses. It might permit four Codex jobs and four Antigravity jobs with six jobs total. The runner enforces both limits and reports usable capacity so the dispatcher need not understand harness names. A custom executor can expose a distinct model name when policy needs to select that execution path.

The runner maintains a connection for new assignments. Each assignment carries exactly four fields: run ID, run key, requested model, and requested effort. The daemon chooses an executor and passes those four values across the execution boundary. The executor authenticates to the run API with that run key and obtains everything required to execute, including the task, workflow context, repository declarations, resolved guidance, and scoped execution inputs. The run API checks that the key belongs to the requested active run. The long-lived runner credential stays with the daemon. [Two-part executor architecture in Tines PR 352](https://github.com/tbuckley/tines/pull/352)

```mermaid
sequenceDiagram
    participant S as Shunt server
    participant R as Runner daemon
    participant E as Executor
    R->>S: Connect and advertise capacity
    S-->>R: Run ID, run key, model, effort
    R->>E: Delegate assignment
    E->>S: Fetch launch inputs with run key
    S-->>E: Inputs for this attempt
    E->>E: Check out repository and invoke harness
```

Start every run with a fresh checkout, including retries and rework on the same branch. Record repository and revision actually checked out alongside the requested branch or commit. A later run can recover from durable issue state, artifacts, and Git. Repository context may eventually request a shallow clone. Harness selection, process isolation, Git credentials, and executor placement belong to the runner deployment.

### Recovery and outcomes

Persist claim ownership before streaming the assignment. Deduplicate redelivery by run ID, sequence log chunks per run, and settle each attempt once. A retried finish returns its recorded result. The system can fence late mutations and duplicate accounting even when an external tool has already performed a side effect.

| Situation | Shunt behavior |
| --- | --- |
| Assignment unacknowledged for five minutes | Fail the launch, make the issue eligible for normal retry, and apply runner backoff. A reconnecting runner reconciles before executing stale work. |
| Delivered or running attempt loses contact | Apply the five-minute offline grace period. Settle an abandoned attempt and revoke its key. A started attempt interrupted by runner loss incurs no issue strike. |
| Runner restarts | Reconcile owned run IDs automatically. Return settled IDs so the daemon can terminate surviving workers. Track local stop acknowledgement separately from server settlement. |
| Valid progress or ordinary stall | Progress clears the consecutive-strike count. A stall consumes a strike and can park the issue for attention at the configured limit. Parking and supervisor quarantine have distinct causes. |
| Explicit cancellation or rate limit | Cancel a never-started assignment without an issue strike. For admitted work, Shunt records the stop request and accepts an acknowledgement only for the matching run and request. Replaying the acknowledgement has no additional effect. Respect reported runner backoff before allocating further work. Resuming a parked issue restores ordinary eligibility checks. |

Preserve the reported process result even when the issue has already advanced. A quiet but connected executor can still be running. Use liveness and ownership to distinguish interrupted work from ordinary failure. An operator can inspect assigned runner, model, effort, claim, logs, outcome, and retry state from the CLI. [Tines settlement and offline sweep](https://github.com/tbuckley/tines/blob/264c86dcd2577924be4fa5e50ca231be18f036c4/apps/web/src/lib/server/supervisor/engine.ts#L1436) · [Runner reconciliation](https://github.com/tbuckley/tines/blob/264c86dcd2577924be4fa5e50ca231be18f036c4/apps/web/src/lib/server/api/runner-protocol.ts#L698)

## Versioned writes and activity streams

A mutation normally declares the base version of the resource it intends to change. The server checks it in the write transaction. If it is stale, return a conflict with enough information to fetch current state. The caller decides whether its reasoning still holds. In particular, a CI check for one commit cannot advance an issue whose pull request changed in the meantime.

| Operation | Concurrency and visibility |
| --- | --- |
| Edit, transition, approve, or attach evidence | Check the base version. A committed issue change advances its version, including changes to comments, artifacts, and effective blocked status. |
| Post a comment | Check by default. An author appending an observation independent of current state can use `--blind`. A successful blind append still advances the version and records activity. |
| Add or remove a relation | Use version-free set semantics. An already present addition or already absent removal succeeds silently. Actual changes still pass graph and authority checks. Prefer to advance both endpoint versions and commit one event referencing both. |
| Change a related issue | Each issue has its own version. If a change makes another issue blocked or unblocked, advance that affected issue and include it in notifications. Unrelated edits to a neighbor’s description do not propagate. |

An explicit blind append skips a concurrency check. Replay protection addresses a different question: did the server already commit this request? Provide deduplication for retryable creates, appends, uploads, and terminal reports so a lost response does not duplicate work. Other append operations may acquire a blind form when their callers have the same need.

### What enters the log

Give each committed, user-visible instance change a sequence number and timestamp in that instance’s log. The event names affected resource types and IDs, including deletions, and one or more change kinds such as `blocking_relations_added`. Consumers fetch current state for values. Include the acting key’s record ID, workflow state, state actor and run when applicable. Transition events retain both endpoints and the action. The key record identifies its owner and applicable actor. Never include bearer secrets in an event.

Routine heartbeats and routing changes, including evaluations and their results, are silent. A committed assignment produces activity. Visible changes to a top-level runner’s availability or capabilities belong in the owner’s private log. Consumers maintain a separate cursor for each instance and private user log they can read. Sequences from different logs cannot be compared.

### Subscriptions and resynchronization

The CLI and API support forward subscriptions filtered by issue state, external actor query, or change kind. For a query over issues, report entry, updates while an issue still matches, and exit when it leaves. Evaluate membership before and after the change so an actor learns when to stop watching an issue. Include an affected dependent in the result even when the original mutation targeted its last blocker.

Clients can start at a sequence or timestamp, request a snapshot, or follow events alone. A requested snapshot contains issues matching the query **now**, including on resync from an older cursor. Bind the snapshot to a high-water sequence and deliver later changes without a gap. Distinguish any requested historical replay from the forward tail so a client cannot apply old notifications as newer snapshot state. Change-kind filters can also request a snapshot. An explicit cursor older than retained history returns an error. The client can then request a fresh snapshot. Tines’s newest-first events listing remains a reference for attribution; Shunt’s durable forward cursor is a new contract. [Tines events endpoint](https://github.com/tbuckley/tines/blob/264c86dcd2577924be4fa5e50ca231be18f036c4/apps/web/src/routes/api/v1/events/%2Bserver.ts#L44-L103)

## Execution inputs, evidence, and usage

### Guidance and journals

Support scoped prompt items, skills, repositories, and environment entries. Within an instance, match every supplied dimension of a context entry against the project, workflow state, label, or issue. Apply matching entries in deterministic order, from broader scopes to more specific scopes. The implementation chooses the precedence among partially overlapping scopes. Matching prompt items concatenate even if their names coincide. For a named skill, repository, or environment variable, the more specific matching entry replaces the whole value. Validate repository destinations and skill paths before execution.

At assignment, capture the resolved launch inputs, workflow identity, current definition revision, state entry, and policy decision. Fetch those frozen inputs through the run API. A workflow edit cannot rewrite a run's launch record, settlement, or stop evidence. Keep launch instructions bounded and make older discussion, complete skills, and evidence retrievable with the run key. Tell the executor what was omitted. If required instructions alone exceed the supported bound, expose the problem and hold launch. Keep secret values out of ordinary context reads, activity, and diagnostics.

Project/state journals carry working knowledge across runs. Append atomically even on first creation, retain versions, and guard rewrites with the observed version. An admitted run can launch work and make fresh work mutations only while its assigned state entry remains current. After exit it can report final logs and settle. The runner must still prove that execution stopped before its slot becomes available. Journal contributions stay anchored to their launch context. Team-wide journal maintenance uses an appropriately authorized key. A subsequent visit to the same state can read the accumulated guidance from a fresh workspace.

### Versioned artifacts

Support named text, links, pull request references, individual files, and folder snapshots. Each submitted version has an immutable identity. File versions reference content hashes and folder versions reference a complete manifest. Enforce the transition’s evidence requirements and allow a caller to reaffirm an existing version for the current state entry. For an action with a named file or folder requirement, the authorized caller explicitly submits an immutable version with the observed issue version. In one transaction, validate its issue, kind and name, advance the state, and record the actor and exact artifact reference. A later visit requires an explicit submission again. Uploading an artifact alone leaves the workflow state unchanged. Freshness concerns when evidence was submitted to the workflow; the CI integration is responsible for checking the current commit.

Bound uploads, reject paths that escape the artifact directory, and validate manifests before publication. Commit the version and issue update only after all referenced content is durable. A failed folder upload leaves the previous version usable. An acceptance record can still resolve its pinned version after the logical artifact is replaced. Export HTML as artifact data. The serving path must not turn uploaded content into a hosted site.

### Raw usage and run history

Store supplied usage from the first run-record implementation. Capture input, output, cache-read, and cache-write counts as nullable values alongside the bounded original report, reported model, requested model and effort, reporter, and measurement scope. Distinguish per-attempt evidence from cumulative provider totals. Preserve supplied effort evidence, including a harness reporting that it could not apply the requested effort. Provider provenance is useful in a run record even though harness choice stays out of routing.

Count an accepted terminal report once. Failed runs may report usage, canceled runs may have none, and an invalid optional counter must not prevent settlement. Represent unknown values explicitly. A command-only executor need not invent token counts. Support per-run inspection and project/time-window export. Keeping measurements and normalization provenance allows a later valuation against a specified rate set without rewriting history. Pricing tools are independent of bringing Shunt into service.

## Operator interfaces

The CLI should be sufficient to operate a self-hosted deployment. Use machine-readable results with stable IDs for automation and concise human-readable output for interactive use. The command groups below describe the broader product. Use the first-release gates to determine which commands are required for the first release.

| CLI area | Operations an operator or integration needs |
| --- | --- |
| Instances and identities | Select instance, grant access, create and revoke named keys, configure actor capabilities, register runners, inspect own activity. |
| Projects and workflows | Create, inspect, update, and archive projects. Create and inspect named workflows and update their definitions at an observed revision. Manage context records and inspect an issue’s valid next transitions. |
| Issues | Create, search and filter, edit at an observed version, comment, link, opt runners in/out, inspect blockers, approve/reject quarantine, and transition. |
| Evidence | Append or inspect journals, upload/download artifact versions and folders, reaffirm evidence, inspect launch guidance and secret metadata according to authority. |
| Dispatch and runs | Inspect why an issue is held, distinguish unavailable capacity from a routing error, replace instance policy, inspect active claims, cancel, resume eligible work, inspect results and usage. |
| Sync and maintenance | Snapshot or follow a filtered stream, resume by cursor, extract usage and run history, back up and restore, and inspect or release the restore dispatch hold. |

Report holds in terms an operator can act on: pending approval, an open dependency, a wait for an actor, absent consent, invalid policy output, no matching capacity, an existing claim, or retry parking. Protect secrets and other users’ private runner details while explaining why the caller’s work is waiting.

## Tines features outside Shunt’s scope

This register defines the product boundary. Keep it current when adopting a Tines feature or replacing it with a Shunt behavior. Instance sharing, programmable model routing, and subscribable activity are explicit additions to the earlier self-hosted scope.

| Area | Outside Shunt | Supported boundary |
| --- | --- | --- |
| Hosted execution | Managed runner fleets, server-managed runner installation, upgrades, or provider accounts | Users operate their runners and executors. |
| Session continuation | Provider-session resume, retained workspaces for continuing an earlier attempt | Fresh checkout per run, durable issue history, retry and reconnect. |
| Run authority | Project-scoped and workspace-wide administrative runs | All run keys are issue-scoped. External actors can perform authorized project work. |
| Legacy execution and routing | Tines assignment polling contract, runner types fixed to a harness, ordered runner targets, fixed-precedence routing rules | Stream a four-field assignment, evaluate an instance policy, dispatch an equally acceptable model/effort pair. Ranked options are outside the initial contract. |
| User and organization product | Organizations, invitation workflows, general member roles, interactive browser accounts/sessions, OAuth/SSO, collaborative issue transfer | Direct-user and named integration keys, instance access grants, issue-level runner consent, and limited key capabilities. |
| Publication and distribution | Workflow marketplace, marketplace publication and moderation, hosted libraries, hosted package installation | Manage named workflows and context records through Shunt’s API. |
| Automation frameworks | General trigger/action engine, context-inheritance graphs, generic bulk orchestration, separate epic/subtask hierarchy | Declarative workflows, direct context matching, issue relations, instance routing policy, and external actors. |
| Interfaces and integrations | Bundled web UI, server-side GitHub integration, mandatory compatibility with the existing CLI, MCP adapter, runner wire API, or harness-specific prompt format | Native Shunt CLI/API. Bespoke clients and CI watchers can live outside the server. |
| Hosting and infrastructure | Public HTML artifact hosting, Cloudflare-specific infrastructure, distributed control plane | Self-hosted Rust server, local databases, downloadable evidence. |
| Commercial features | Billing, subscriptions, invoicing, multi-tenant budget allocation, comprehensive pricing catalogues, advanced cost analytics | Raw usage evidence and export. Runner concurrency, retry limits, and backoff remain operational controls. |

## Implementation and acceptance

### First end-to-end milestone

Start with one instance, project, workflow state, runner, executor, and fixed policy result. Use SQLite from the first test. The path is complete when a user can create an issue through the CLI, see a real executor process run, and retrieve the persisted terminal result through a second CLI invocation. Fixed routing and a deterministic local command are acceptable for this milestone. Exercise the real stream, credential handoff, run API, workspace, and finish path.

1. Start the Rust server and connect a runner advertising one model and effort. Create the issue through the CLI and record its ID.

2. Observe a committed assignment. Verify the stream carries exactly the four assignment fields and the executor fetches the correct launch inputs using its run key.

3. Run a deterministic command in a fresh checkout. It verifies a repository fixture and emits a known log marker. Retrieve the marker and process result through the CLI.

4. Drop the connection around delivery, replay a log chunk and a finish request, and confirm there is one run, one terminal result, and no duplicate effects. Restart the server and retrieve the same record.

5. Supply a usage fixture separately from the command. Verify missing counters, failed-run evidence, and replayed reports. This fixed one-shot issue can remain in its workflow state.

### First-release acceptance

Rehearse the complete path in the configured project from an installed Shunt binary. The owner creates an ordinary issue in a named workflow and follows it through assignment, execution, an external wait, and acceptance.

| Gate | Observable acceptance |
| --- | --- |
| Workflow and execution | Use the ordinary CLI/API to create and advance the issue. Run a supported harness on a small repository change in a fresh checkout. Inspect the frozen launch inputs, repository revision, logs, result, and any supplied usage. Verify that the project can run work under its configured routing policy. |
| Scoped actor and evidence | An authorized actor follows its issue or queue, reconnects from a cursor, and takes a configured action at the version it inspected. Reject stale writes and actions outside its authority. Pin the exact required artifact version with the transition. Verify that the owner can retrieve those bytes after replacement. |
| Settlement and verified stop | Reconnect around delivery or finish and recover one committed result. Preserve exact settlement after the workflow advances. Verify that the prior execution's stop hold blocks the next assignment until matching stop evidence arrives. |
| Held restore | Back up and restore the project. Verify the issue, artifact and run history, and restart with dispatch held. Reconcile outstanding claims and stops before the owner confirms the source is fenced and releases the hold. Resume work in the restored project. |

Review new storage and domain changes for dependencies on globally unique issue numbers or an implicit singleton project. Use focused fixtures to verify that references use opaque issue IDs and that numerical lookups and cursors stay in the single-project adapter. When adding project-aware storage, verify that the default-project backfill preserves IDs and history, that each project can have issue 1, and that scoped reads and writes select only the intended project. Verify that an issue-list cursor from another project is rejected even when its numeric bounds match. The release rehearsal uses the single configured project.

### Later delivery gates

The following gates retain the broader roadmap, including operation with multiple projects, sharing, and isolation across instances.

| Gate | Observable acceptance |
| --- | --- |
| Controlled repository work | Use an actual harness to complete a small repository change. Inspect the prompt snapshot, repository revision, logs, evidence, and supplied usage. Test revocation and rejection of stale writes before using real secrets. |
| Parallel and delegated work | Two users share an instance and run different models on approved prerequisites. Exercise consent defaults, quarantine, rejection, a confirmed handoff, and a stall. Keep different instances’ work and private user logs isolated. |
| Programmable routing | Replace the policy while issues are ready, waiting, and assigned. Only affected ready issues reroute. Verify invalid output, temporarily unavailable models, equally acceptable alternatives, and concurrent reservations against the runner’s total limit. |
| Integration and recovery | A CI actor subscribes, disconnects, resynchronizes, and advances only the current PR version. Kill and restart a runner before and after acknowledgement. Verify server settlement, run-key revocation, and local cancellation. |
| Self-development | Execute, verify, and accept a small change to Shunt through Shunt. Deployment of the new server build stays under operator control. |
| Multi-project workflow rehearsals | Create multiple projects and manage their named workflows and context records through the ordinary APIs. Verify project-local numbering, scoped queries, and authorized cross-project relations. Rehearse decomposition, explicit backlog activation, external assessment on an ordinary issue, and acceptance. Separately rehearse implementation, checks, review, rework, and merge with versioned evidence and state-dependent routing. Rework starts a fresh execution. |
| Multi-project and instance restore | Restore a validated backup with dispatch held. Preserve separate project and instance histories and their access boundaries. Reconcile claims and stop holds, confirm the original deployment is fenced, and resume both project workflows. |

### Verification

Test pure decisions independently of transport: dependency resolution, actor targeting, consent, policy freshness, retry classification, and event filter membership. Run database and protocol tests for simultaneous claims, opposing graph edits, first journal append, lost acknowledgements, partial uploads, and stale keys. Use the actual Rust binaries for stream, execution, cancellation, and restore tests. Reconnect an eligible runner to a restored server and verify that dispatch stays held across restart. Verify that exact recovery reports can reconcile claims and stop holds before owner activation. Time-controlled tests should cover the offline grace period, backoff, and a backward clock adjustment.

Two cases deserve explicit regression tests. First, reject a runner-created child while its parent’s runner is finishing: the parent subscriber observes unblocking, its own version advances, and a previously confirmed handoff still counts. Second, replace the routing policy after assignment but before executor startup: the executor must receive the frozen launch decision. Ordinary heartbeats and reevaluations must produce no activity, while the committed assignment does.

## Deployment, backup, and restore

Run one server against a local data volume with an exclusive application lock. Use foreign keys, durable transactions, a versioned schema, bounded uploads and logs, health/readiness reporting, and a separate encryption key for recoverable secrets. Keep bearer values and repository credentials out of ordinary read responses and diagnostics. A database or disk failure must not produce a successful write acknowledgement. Runner deployments control sandboxing and the credentials available to their harnesses.

Provide an offline backup operation that captures the instance database and all referenced immutable blobs consistently. As the registry and multiple instance databases are introduced, include them in the consistent backup. Write a manifest of versions and hashes and back up secret material separately.

Restore in isolation with a persistent dispatch hold. Across restarts, the hold blocks new claims, assignment replay, start admission, execution launch, and run-authored workflow completion. Accept exact recovery reports for previously admitted runs under their existing authority and deadlines. Verify references, instance access, cursors, and artifact bytes. Reconcile credentials, claims, and stop holds before the owner confirms the original deployment is fenced and releases the observed restore hold. Release requires all live claims and stop holds to be resolved. See [offline database maintenance](offline-backup.md).

## Deferred design

### Built-in issue schedules

Built-in cron issue creation, manual schedule triggers, enable and disable controls, and schedule pause and resume are deferred beyond the current scope. Users and authorized integrations can still create ordinary issues and take permitted workflow actions, including explicit activation from an external wait.

The future design uses five-field cron evaluated against UTC instants in an IANA time zone. A nonexistent local time has no occurrence. Both instants in a repeated local time can fire once. On restart, skip missed occurrences and calculate the next future time. Each occurrence creates an ordinary issue in its configured workflow, which can begin in an external wait. Commit the issue and its receipt together, and allow only one receipt per scheduled instant. A manual trigger can replay an accepted request by its ID. For optional non-overlap, wait until the prior issue is terminal, any run has settled, and any outstanding stop hold has cleared.

When scheduling is introduced, keep it paused on restored copies. Resume from a future occurrence without catching up missed ticks. Preserve schedule definitions and occurrence history in backup and restore. Verify duplicate ticks, daylight-saving boundaries, backward clock adjustments, and restore behavior with a controlled clock.

### Bulk transfer and cutover tooling

Defer dedicated bulk import and export for projects, workflow definitions, and context. Also defer dedicated tools for importing data and cutting over from another control plane. Standard authenticated APIs support operations on individual records. Shunt backup and restore and extraction of usage and run history remain in scope.

For future imports, select only the requested projects and their dependency/context closure. Preserve project-local references, workflow definitions and state, labels, links, comments, journals, artifact versions and hashes, run history, and available raw usage. Record source identifiers and gaps. Imported runs are historical. Re-provision secrets and keys, assign instance ownership, and translate routing and project-scoped tasks into instance policy and external actors. Report unsupported features and unresolved dependencies before activation.

Trial the import with dispatch held and automated integrations paused. At cutover, stop source dispatch and any automated triggers, drain or stop live work, freeze source writes, import the final consistent dataset, and compare counts, graph references, state, effective context, evidence hashes, and usage. Validate credentials and reconnect runners before enabling the new instance. Verify both project workflows on Shunt after cutover. Rollback must account for any external work already performed and prevent both deployments from triggering the same recurring work.

## Open implementation choices

Rego is the leading policy-language candidate. Confirm embeddability, deterministic evaluation over a supplied input, and bounded evaluation cost in Rust. A shallow-clone setting in repository context, blind writes for append operations beyond comments, exact stream framing, and activity retention duration remain open. These choices do not change the first round trip or the rules for approval, consent, versioning, and assignment.

The reviewed Tines revisions are optional references for engineering lessons. The split-executor PR illustrates process separation. Shunt defines its own assignment and executor-side fetch. [Tines](https://github.com/tbuckley/tines/tree/264c86dcd2577924be4fa5e50ca231be18f036c4) · [tines-runner-rs](https://github.com/dstoc/tines-runner-rs/tree/5e94dbc870378c1de3d73659789b1d7130f483f0)
