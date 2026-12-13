// Agent Store entry points are wired by the local integration cutover.
pub(crate) mod activity;
pub(crate) mod actor_activity;
pub(crate) mod agent_controls;
pub(crate) mod agent_routes;
pub(crate) mod agent_work;
#[allow(dead_code)]
pub(crate) mod agents;
pub(crate) mod artifact_reaffirmations;
pub(crate) mod artifacts;
mod blockers;
mod comments;
pub(crate) mod context;
pub(crate) mod definitions;
pub(crate) mod dispatch;
pub(crate) mod execution_access;
pub(crate) mod external_project_grants;
pub(crate) mod folders;
pub(crate) mod gates;
mod guidance;
pub(crate) mod instance_configuration;
pub(crate) mod integration_keys;
pub(crate) mod integration_reads;
pub(crate) mod issue_changes;
pub(crate) mod issue_labels;
mod issue_metadata;
pub(crate) mod issue_parking;
pub(crate) mod issue_watch;
pub(crate) mod issues;
pub(crate) mod journals;
pub(crate) mod member_keys;
mod opaque_cursor;
#[cfg(test)]
#[path = "store/owner_project_tests.rs"]
mod owner_project_tests;
mod pending_cancel;
pub(crate) mod project_archive;
pub(crate) mod project_graph;
pub(crate) mod project_maintenance;
pub(crate) mod project_pause;
mod project_registry;
pub(crate) use project_registry::AUTO_PROJECT_ID;
pub(crate) mod profile_backoff;
mod proposals;
pub(crate) mod restore;
pub(crate) mod run_logs;
pub(crate) mod runner_activity;
pub(crate) mod runner_backoff;
pub(crate) mod runner_pickup;
pub(crate) mod runner_registry;
pub(crate) mod shared_runs;
mod transitions;
pub(crate) mod usage_export;

use std::{collections::BTreeMap, path::Path, sync::Arc};

use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use shunt::claim_lifecycle::{IssueStatus, IssueStatusInput, STALL_LIMIT};
use shunt::protocol::*;
use shunt::runner_declaration::RunnerConnection;
use shunt::workflow::{WORKFLOW_REVISION, WorkflowStateId};
use shunt::workflow_graph::{StateCategory, WorkflowDefinition};
use uuid::Uuid;

use crate::{auth::Keys, recovery};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid credentials or run authority")]
    Unauthorized,
    #[error("issue not found")]
    Missing,
    #[error("workflow or revision not found")]
    MissingWorkflow,
    #[error("workflow name is ambiguous; use its UUID")]
    AmbiguousWorkflow(Vec<Uuid>),
    #[error("artifact version or name not found for this issue")]
    MissingArtifact,
    #[error("{0}")]
    Conflict(&'static str),
    #[error(
        "required launch context needs {required_bytes} instruction bytes; limit is {limit_bytes}"
    )]
    LaunchInstructionLimit {
        limit_bytes: usize,
        required_bytes: usize,
    },
    #[error("cannot remove state {state}: referenced by {kind} {reference}")]
    WorkflowStateInUse {
        state: Uuid,
        kind: String,
        reference: String,
    },
    #[error("cannot retire workflow {workflow}: referenced by {kind} {reference}")]
    WorkflowInUse {
        workflow: Uuid,
        kind: String,
        reference: String,
    },
    #[error("{0}")]
    Invalid(&'static str),
    #[error("artifact evidence does not satisfy this action")]
    ArtifactGates(Vec<shunt::artifact_gate::GateCheck>),
    #[error("another project now has the next pickup offer")]
    OfferProjectChanged,
    #[error("frozen runner capability is currently unavailable")]
    CapabilityUnavailable,
    #[error("invalid stored activity")]
    InvalidActivity,
    #[error("could not generate a claim list cursor")]
    ClaimCursorUnavailable,
    #[error("invalid stored folder manifest")]
    InvalidFolderManifest,
    #[error("database operation failed")]
    Database(#[from] rusqlite::Error),
    #[error("invalid stored record")]
    Json(#[from] serde_json::Error),
}
type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
const RUNNER_ID: &str = "11111111-1111-4111-8111-111111111111";
const RELEASED_SCHEMA: u32 = 91; // v0.4.9
pub(crate) const SCHEMA_VERSION: u32 = 92;

#[cfg(test)]
enum RunAccess {
    Read,
    #[cfg(test)]
    Start(Uuid),
    Report(Uuid),
}

pub struct Settlement {
    pub receipt: Receipt,
    pub recorded: bool,
}

#[derive(serde::Serialize, ts_rs::TS)]
pub(crate) struct OwnerIssueDetail {
    proposal: Option<proposals::ProposalView>,
    duplicate_of: Option<String>,
    parent: Option<String>,
    children: Vec<String>,
    children_truncated: bool,
    blockers: Vec<blockers::Blocker>,
    blocks: Vec<String>,
    blocks_truncated: bool,
    issue_id: Uuid,
    number: u64,
    title: String,
    description: Option<String>,
    version: u64,
    strikes: u32,
    previous_attempts: Vec<PreviousAttempt>,
    workflow_state: Option<String>,
    workflow_id: String,
    workflow_name: String,
    workflow_state_name: Option<String>,
    workflow_state_category: Option<String>,
    workflow_state_kind: Option<String>,
    state_entry_version: Option<i64>,
    workflow_revision: u32,
    status: &'static str,
    hold_reason: Option<String>,
    effective_status: IssueStatus,
    route: IssueRoute,
    pickup_hold_reason: Option<String>,
    manually_parked: bool,
    claim: Option<IssueClaim>,
    recent_claims: Vec<RecentIssueClaim>,
    run: Option<IssueBoundAttempt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    transition_evidence: Option<TransitionEvidence>,
}

impl agent_routes::Hold {
    fn legacy_reason(&self) -> &'static str {
        match self {
            Self::MissingPolicy => "missing_policy",
            Self::Pending => "route_pending",
            Self::Undefined => "route_undefined",
            Self::Conflicting => "route_conflicting",
            Self::Invalid => "route_invalid",
            Self::EvaluationFailed => "route_evaluation_failed",
        }
    }
}

/// The current route visible in issue detail, without a dispatch decision ID.
#[derive(serde::Serialize, ts_rs::TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum IssueRoute {
    Ineligible,
    Held { reason: agent_routes::Hold },
    Agent { pairs: Vec<agent_routes::RoutePair> },
    ExternalActor { actor: String },
    User { user_id: String },
    AnyUser,
    AnyActor,
}

impl From<agent_routes::RouteView> for IssueRoute {
    fn from(route: agent_routes::RouteView) -> Self {
        use agent_routes::RouteView;
        use shunt_policy::Destination;
        match route {
            RouteView::Ineligible => Self::Ineligible,
            RouteView::Held(reason) => Self::Held { reason },
            RouteView::Routed { destination, .. } => match destination {
                Destination::Agent { pairs } => Self::Agent {
                    pairs: pairs
                        .into_iter()
                        .map(agent_routes::RoutePair::from)
                        .collect(),
                },
                Destination::ExternalActor { actor } => Self::ExternalActor { actor },
                Destination::User { user_id } => Self::User { user_id },
                Destination::AnyUser => Self::AnyUser,
                Destination::AnyActor => Self::AnyActor,
            },
        }
    }
}

#[derive(serde::Serialize, ts_rs::TS)]
struct PreviousAttempt {
    id: String,
    recovery: Option<String>,
    result: Option<Receipt>,
    launch: Launch,
}

#[derive(serde::Serialize, ts_rs::TS)]
struct IssueBoundAttempt {
    id: String,
    runner: String,
    phase: &'static str,
    launch: Launch,
    logs: Vec<LogChunk>,
    result: Option<Receipt>,
    recovery: Option<String>,
    stop_pending: bool,
}

#[derive(serde::Serialize, ts_rs::TS)]
struct IssueClaim {
    id: String,
    run_id: String,
    state_entry: i64,
}

#[derive(serde::Serialize, ts_rs::TS)]
struct RecentIssueClaim {
    #[serde(flatten)]
    claim: IssueClaim,
    outcome: Option<String>,
}

impl IssueClaim {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            run_id: row.get(1)?,
            state_entry: row.get(2)?,
        })
    }
}

#[derive(serde::Serialize, ts_rs::TS)]
struct TransitionEvidence {
    actor: String,
    action: String,
    from_entry_version: i64,
    issue_version: i64,
    workflow_revision: u32,
    artifacts: Vec<PinnedArtifact>,
}

#[derive(serde::Serialize, ts_rs::TS)]
struct PinnedArtifact {
    version_id: String,
    name: String,
    kind: shunt::workflow_graph::ArtifactKind,
    content_type: Option<String>,
}

#[derive(serde::Serialize, ts_rs::TS)]
pub(crate) struct IssueRunHistory {
    issue_id: Uuid,
    run: agents::AgentHistory,
}

#[derive(serde::Serialize, ts_rs::TS)]
pub(crate) struct IssueUsage {
    issue_id: Uuid,
    run_id: Uuid,
    phase: &'static str,
    usage_scope: &'static str,
    usage: Option<Value>,
}

pub(crate) struct Tick {
    pub(crate) dispatch_changed: bool,
    pub(crate) runner_activity_error: Option<Error>,
}

pub struct Store {
    db: Connection,
    clock: Box<dyn Fn() -> i64 + Send>,
    deployment_backoff_clock: Option<runner_backoff::Clock>,
    deployment_pickup_clock: Option<runner_backoff::Clock>,
    profile_backoff: profile_backoff::ProfileState,
    dispatch_changed: bool,
    connections: Arc<BTreeMap<Uuid, RunnerConnection>>,
    pending_runner_disconnects: BTreeMap<Uuid, (Uuid, i64)>,
    keys: Keys,
    repository_lookup_failure: Option<(Uuid, Vec<shunt::context::ContextSource>)>,
}

/// Build an empty reference for offline schema validation.
pub(crate) fn schema_reference() -> anyhow::Result<Connection> {
    let mut db = Connection::open_in_memory()?;
    db.pragma_update(None, "foreign_keys", true)?;
    let mut tx = db.transaction()?;
    bootstrap_schema(&mut tx)?;
    tx.commit()?;
    Ok(db)
}

fn bootstrap_schema(tx: &mut Transaction<'_>) -> anyhow::Result<()> {
    bootstrap_v91(tx)?;
    migrate_v92(tx)
}

// Preserve the released schema verbatim. Fresh stores take the same final
// step as upgraded stores, including all views, triggers and indexes.
fn bootstrap_v91(tx: &mut Transaction<'_>) -> anyhow::Result<()> {
    tx.execute_batch(include_str!("schema.sql"))?;
    tx.execute(
        "INSERT INTO instance_users(id,active) VALUES ('user',1)",
        [],
    )?;
    let starter = definitions::starter();
    definitions::install(tx, &starter)?;
    project_registry::create(
        tx,
        agent_work::PROJECT,
        agent_work::PROJECT,
        starter.id,
        starter.revision,
    )?;
    tx.execute(
        "INSERT INTO configured_project(id) VALUES (?)",
        [agent_work::PROJECT],
    )?;
    tx.execute_batch(include_str!("store/claim_handoffs.sql"))?;
    tx.execute_batch(include_str!("store/agent_routes.sql"))?;
    tx.execute_batch(include_str!("store/route_activity.sql"))?;
    tx.execute("INSERT INTO routing_policy VALUES (1,1,NULL)", [])?;
    tx.pragma_update(None, "user_version", RELEASED_SCHEMA)?;
    Ok(())
}

fn migrate_v92(tx: &Transaction<'_>) -> anyhow::Result<()> {
    tx.execute_batch(include_str!("store/issue_hierarchy.sql"))?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    Ok(())
}

fn startup_schema(db: &Connection) -> anyhow::Result<u32> {
    let version: u32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    anyhow::ensure!(
        matches!(version, RELEASED_SCHEMA | SCHEMA_VERSION),
        "unrecognized Shunt schema"
    );
    Ok(version)
}

#[cfg(test)]
pub(crate) fn require_current_schema(db: &Connection) -> anyhow::Result<()> {
    let version: u32 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    anyhow::ensure!(version == SCHEMA_VERSION, "unrecognized Shunt schema");
    Ok(())
}

impl Store {
    /// Read one required row through the live application's SQLite connection.
    pub fn check_readiness(&self) -> rusqlite::Result<()> {
        self.db.query_row(
            "SELECT revision FROM routing_policy WHERE singleton=1",
            [],
            |row| row.get::<_, i64>(0).map(|_| ()),
        )
    }

    pub fn open(
        path: &Path,
        keys: Keys,
        definition: Option<&WorkflowDefinition>,
    ) -> anyhow::Result<Self> {
        let origin = Instant::now();
        let epoch = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
        Self::open_at_bound(
            path,
            keys,
            definition,
            Box::new(move || epoch + origin.elapsed().as_secs() as i64),
            None,
        )
    }

    pub(crate) fn open_bound(
        path: &Path,
        keys: Keys,
        boundary: crate::deployment::Boundary<'_>,
    ) -> anyhow::Result<Self> {
        let origin = Instant::now();
        let epoch = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
        Self::open_at_bound(
            path,
            keys,
            None,
            Box::new(move || epoch + origin.elapsed().as_secs() as i64),
            Some(boundary),
        )
    }

    #[cfg(test)]
    fn open_at(
        path: &Path,
        keys: Keys,
        definition: Option<&WorkflowDefinition>,
        clock: Box<dyn Fn() -> i64 + Send>,
    ) -> anyhow::Result<Self> {
        Self::open_at_bound(path, keys, definition, clock, None)
    }

    fn open_at_bound(
        path: &Path,
        keys: Keys,
        definition: Option<&WorkflowDefinition>,
        clock: Box<dyn Fn() -> i64 + Send>,
        boundary: Option<crate::deployment::Boundary<'_>>,
    ) -> anyhow::Result<Self> {
        let fresh = path == Path::new(":memory:") || !path.try_exists()?;
        anyhow::ensure!(
            !fresh || boundary.is_none(),
            "registered instance database is missing"
        );
        let mut db = if fresh {
            Connection::open(path)?
        } else {
            // SQLite may need to roll back a hot journal before reading the schema.
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?
        };
        let sync_mode = if cfg!(test) { "OFF" } else { "FULL" };
        db.execute_batch(&format!(
            "PRAGMA foreign_keys=ON; PRAGMA locking_mode=EXCLUSIVE; PRAGMA synchronous={sync_mode};"
        ))?;
        if let Some(boundary) = boundary {
            boundary.attach(&db)?;
        } else if !fresh {
            // Preserve legacy fixture reads while preventing a deployment file
            // from being started by itself and writing past the shared ledger.
            startup_schema(&db)?;
            let bound: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM deployment_instance_binding)",
                [],
                |row| row.get(0),
            )?;
            anyhow::ensure!(
                !bound,
                "registered instance must run through its deployment"
            );
        }
        let mut tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Exclusive)?;
        if fresh {
            bootstrap_schema(&mut tx)?;
        } else {
            if startup_schema(&tx)? == RELEASED_SCHEMA {
                let mut reference = Connection::open_in_memory()?;
                let mut released = reference.transaction()?;
                bootstrap_v91(&mut released)?;
                anyhow::ensure!(
                    crate::backup::objects(&tx)? == crate::backup::objects(&released)?,
                    "unrecognized Shunt schema"
                );
                anyhow::ensure!(
                    tx.prepare("PRAGMA foreign_key_check")?
                        .query([])?
                        .next()?
                        .is_none(),
                    "unresolved database references"
                );
                migrate_v92(&tx)?;
            }
            anyhow::ensure!(
                tx.prepare("PRAGMA foreign_key_check(workflow_states)")?
                    .query([])?
                    .next()?
                    .is_none(),
                "workflow state revision has no definition"
            );
        }
        definitions::verify(&tx)?;
        definitions::verify_project_references(&tx)?;
        agent_routes::verify(&tx)?;
        agents::verify_startup_project_scope(&tx)?;
        issue_labels::verify(&tx)?;
        issue_parking::verify(&tx)?;
        project_pause::verify_default_workflow_history(&tx)?;
        project_pause::verify_pickup_history(&tx)?;
        execution_access::verify(&tx)?;
        execution_access::verify_seed(&tx, &keys)?;
        runner_registry::verify(&tx)?;
        runner_backoff::verify_local(&tx)?;
        runner_activity::verify(&tx)?;
        runner_registry::verify_seed(&tx, &keys)?;
        #[cfg(test)]
        if let Some(bearer) = keys.fixture_runner() {
            runner_registry::fixture(&tx, &keys, bearer)?;
        }
        project_archive::verify(&tx)?;
        shared_runs::verify_registration_projects(&tx)?;
        integration_keys::verify(&tx)?;
        external_project_grants::verify(&tx)?;
        #[cfg(test)]
        if let Some(bearer) = keys.fixture_integration() {
            integration_keys::provision_fixture(&tx, &keys, bearer)?;
        }
        if let Some(definition) = definition {
            definitions::install(&tx, definition)?;
        }
        // Holds describe this process's live runner view. Rebuild them after restart.
        tx.execute_batch(
            "CREATE TEMP TABLE routing_holds (
            issue TEXT PRIMARY KEY, version INTEGER NOT NULL, revision INTEGER NOT NULL,
            workflow_revision INTEGER NOT NULL, capacity TEXT NOT NULL, reason TEXT NOT NULL
        ) STRICT;",
        )?;
        let floor: i64 = tx.query_row(
            "SELECT observed FROM recovery_clock WHERE singleton=1",
            [],
            |r| r.get(0),
        )?;
        let offset = (floor - clock()).max(0);
        let clock = Box::new(move || clock() + offset);
        recovery::restart(&tx, clock())?;
        runner_activity::restart(&tx, clock())?;
        let mismatch: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM runs WHERE finish IS NULL AND recovery IS NULL AND seed_id != ?)", [keys.fingerprint()], |r|r.get(0))?;
        anyhow::ensure!(
            !mismatch,
            "drain active runs before replacing the server seed"
        );
        tx.commit()?;
        Ok(Self {
            dispatch_changed: false,
            connections: Arc::default(),
            pending_runner_disconnects: BTreeMap::new(),
            clock,
            deployment_backoff_clock: None,
            deployment_pickup_clock: None,
            profile_backoff: Default::default(),
            db,
            keys,
            repository_lookup_failure: None,
        })
    }

    fn sweep_at(&mut self, now: i64) -> Result<bool> {
        let tx = self.db.transaction()?;
        let retired = runner_registry::settle_retired_deployment_runs(&tx)?;
        let changed_backoff = runner_backoff::advance_local(&tx, now)?;
        let changes = recovery::expire(&tx, now)? || retired || changed_backoff;
        tx.commit()?;
        self.dispatch_changed |= changes;
        Ok(changes)
    }

    pub(crate) fn tick(&mut self) -> Result<Tick> {
        self.sweep_at((self.clock)())?;
        // Recovery already committed. An unavailable audit write must not
        // hide the scheduler wake; its exact generation remains queued.
        Ok(Tick {
            dispatch_changed: std::mem::take(&mut self.dispatch_changed),
            runner_activity_error: self.retry_runner_disconnects().err(),
        })
    }

    pub fn holds(&self, bearer: &str) -> Result<Vec<String>> {
        let credential = runner_registry::authenticate(&self.db, &self.keys, bearer)?;
        if credential.retired {
            return Err(Error::Unauthorized);
        }
        let mut stmt = self.db.prepare(
            "SELECT id FROM runs WHERE runner=? AND runner_credential=? AND stop_pending=1",
        )?;
        Ok(stmt
            .query_map(
                params![credential.runner.to_string(), credential.generation],
                |r| r.get(0),
            )?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn recover_holds(&mut self, bearer: &str) -> Result<Vec<String>> {
        let credential = runner_registry::authenticate(&self.db, &self.keys, bearer)?;
        if credential.retired {
            return Err(Error::Unauthorized);
        }
        let holds = self.settled_stop_holds(credential)?;
        self.release_startup_holds(credential, &holds)?;
        self.holds(bearer)
    }

    /// Return the runner directive and whether this observation changed dispatch eligibility.
    pub fn ownership(
        &mut self,
        id: Uuid,
        bearer: &str,
        report: OwnershipReport,
    ) -> Result<(Directive, bool)> {
        let tx = self.db.transaction()?;
        let credential = runner_registry::authenticate(&tx, &self.keys, bearer)?;
        let runner = credential.runner;
        let run = id.to_string();
        let runner_id = runner.to_string();
        let matches_generation: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE id=? AND runner=? AND runner_credential=?)",
            params![run, runner_id, credential.generation],
            |row| row.get(0),
        )?;
        if !matches_generation {
            return Ok((Directive::Stop, false));
        }
        if credential.retired {
            let execution = report.execution_id.to_string();
            let exact_pending = matches!(report.observation, Ownership::Stopped)
                && tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM runs WHERE id=? AND execution_id=? AND stop_pending=1 AND issue_id IS NULL)",
                    params![run, execution], |row| row.get::<_, bool>(0),
                )?;
            if !exact_pending {
                return Ok((Directive::Stop, false));
            }
            runner_registry::settle_reported_retired_run(&tx, &runner_id, &run)?;
            if tx.execute(
                "UPDATE runs SET stop_pending=0 WHERE id=? AND runner=? AND runner_credential=?
                 AND execution_id=? AND stop_pending=1 AND (finish IS NOT NULL OR recovery IS NOT NULL)
                 AND issue_id IS NULL",
                params![run, runner_id, credential.generation, execution],
            )? != 1 {
                return Err(Error::InvalidActivity);
            }
            agents::run_event(&tx, "local_stop_verified", &runner_id, &run)?;
            tx.commit()?;
            return Ok((Directive::Stop, true));
        }
        let now = (self.clock)();
        if let Some(result) = agents::observe(&tx, runner, id, &report, now)? {
            tx.commit()?;
            return Ok(result);
        }
        #[cfg(not(test))]
        return Ok((Directive::Stop, false));

        #[cfg(test)]
        {
            // Before admission the daemon can ask about a possibly delayed start.
            // After admission only this execution's outstanding stop hold can be reconciled.
            let load = || {
                tx.query_row(
                    "SELECT id,issue_id,execution_id,launch,finish,receipt,recovery,stop_pending FROM runs
                     WHERE id=? AND runner=? AND ((execution_id IS NULL AND recovery IS NULL)
                     OR (execution_id=? AND stop_pending=1))",
                    params![id.to_string(), runner.to_string(), report.execution_id.to_string()],
                    Run::from_row,
                ).optional()
            };
            let Some(run) = load()? else {
                return Ok((Directive::Stop, false));
            };
            let expired =
                run.finish.is_none() && run.recovery.is_none() && recovery::expire(&tx, now)?;
            let current = if expired { load()? } else { Some(run) };
            let (directive, changed) =
                Self::observe(&tx, runner, current, report.observation, now)?;
            tx.commit()?;
            Ok((directive, expired || changed))
        }
    }

    #[cfg(test)]
    fn observe(
        tx: &Transaction<'_>,
        runner: Uuid,
        run: Option<Run>,
        observation: Ownership,
        now: i64,
    ) -> Result<(Directive, bool)> {
        let Some(run) = run else {
            return Ok((Directive::Stop, false));
        };
        if run.execution.is_none() {
            if restore::identity(tx)?.is_some() {
                return Ok((Directive::Stop, false));
            }
            let directive = match observation {
                Ownership::Live => Directive::Continue,
                Ownership::Exited | Ownership::Stopped => Directive::AwaitAdmission,
            };
            return Ok((directive, false));
        }
        let active = run.finish.is_none() && run.recovery.is_none();
        if matches!(observation, Ownership::Live) {
            if active {
                tx.execute(
                    "UPDATE runs SET owner_deadline=?,reconcile_deadline=NULL WHERE id=?",
                    params![now + recovery::GRACE, run.id],
                )?;
            }
            // A settled executor may still be waiting for its finish acknowledgement.
            let directive = if run.recovery.is_some() {
                Directive::Stop
            } else {
                Directive::Continue
            };
            return Ok((directive, false));
        }
        if active {
            recovery::interrupt(tx, &run.id, &run.issue)?;
        }
        let stopped = matches!(observation, Ownership::Stopped);
        if stopped {
            tx.execute("UPDATE runs SET stop_pending=0 WHERE id=?", [&run.id])?;
            changed(
                tx,
                "local_stop_verified",
                &runner.to_string(),
                &run.issue,
                &run.id,
            )?;
        }
        Ok((Directive::Stop, active || stopped))
    }

    pub fn runner(&self, bearer: &str) -> Result<Uuid> {
        runner_registry::authorize(&self.db, &self.keys, bearer)
    }

    #[cfg(test)]
    fn with_run<T>(
        &mut self,
        id: Uuid,
        bearer: &str,
        access: RunAccess,
        operation: impl FnOnce(&Transaction<'_>, &Run, i64) -> Result<T>,
    ) -> Result<T> {
        if !self.keys.valid_run(id, bearer) {
            return Err(Error::Unauthorized);
        }
        let tx = self.db.transaction()?;
        let now = (self.clock)();
        let load = || {
            tx.query_row(
                "SELECT id,issue_id,execution_id,launch,finish,receipt,recovery,stop_pending
                 FROM runs WHERE id=? AND seed_id=? AND recovery IS NULL AND issue_id IS NOT NULL",
                params![id.to_string(), self.keys.fingerprint()],
                Run::from_row,
            )
            .optional()
        };
        let run = load()?.ok_or(Error::Unauthorized)?;
        match access {
            RunAccess::Report(execution) => run.require_execution(execution)?,
            #[cfg(test)]
            RunAccess::Start(execution) if run.execution.is_some() && run.finish.is_none() => {
                run.require_execution(execution)
                    .map_err(|_| Error::Conflict("another executor owns this start"))?;
            }
            #[cfg(test)]
            RunAccess::Start(_) => (),
            RunAccess::Read => (),
        }
        // Replays of an accepted finish must not settle another claim or advance its clock.
        let expired = run.finish.is_none() && recovery::expire(&tx, now)?;
        let run = if expired { load()? } else { Some(run) };
        // Commit a deadline that was reached before the authenticated operation.
        let result = match run {
            Some(run) => Ok(operation(&tx, &run, now)?),
            None => Err(Error::Unauthorized),
        };
        tx.commit()?;
        self.dispatch_changed |= expired;
        result
    }

    #[cfg(test)]
    pub fn start(&mut self, id: Uuid, key: &str, start: Start) -> Result<()> {
        let connection = self.fixture_connection();
        let access = RunAccess::Start(start.execution_id);
        self.with_run(id, key, access, |tx, run, now| {
            if run.finish.is_some() {
                return Err(Error::Unauthorized);
            }
            restore::allow_work(tx)?;
            let deadline = now + recovery::GRACE;
            if run.execution.is_some() {
                return Ok(());
            }
            if !dispatch::pending_can_start(tx, &connection, parse_id(RUNNER_ID)?, &run.id)? {
                return Err(Error::CapabilityUnavailable);
            }
            tx.execute(
                "UPDATE runs SET execution_id=?,owner_deadline=?,stop_pending=1 WHERE id=?",
                params![start.execution_id.to_string(), deadline, run.id],
            )?;
            changed(tx, "run_started", &run.id, &run.issue, &run.id)
        })
    }

    #[cfg(test)]
    pub fn launch(&mut self, id: Uuid, key: &str) -> Result<Launch> {
        self.with_run(id, key, RunAccess::Read, |tx, run, _| {
            run.running()?;
            restore::allow_work(tx)?;
            run.current_entry(tx)
        })
    }

    pub fn finish(
        &mut self,
        id: Uuid,
        key: &str,
        execution: Uuid,
        report: Finish,
    ) -> Result<Settlement> {
        #[cfg(test)]
        if !agents::is_agent(&self.db, id)? {
            return self.finish_legacy(id, key, execution, report);
        }
        self.finish_agent(id, key, execution, report)
    }

    #[cfg(test)]
    fn finish_legacy(
        &mut self,
        id: Uuid,
        key: &str,
        execution: Uuid,
        report: Finish,
    ) -> Result<Settlement> {
        self.with_run(id, key, RunAccess::Report(execution), |tx, run, _| {
            let encoded = serde_json::to_string(&report)?;
            if let (Some(finish), Some(receipt)) = (&run.finish, &run.receipt) {
                if &encoded != finish {
                    return Err(Error::Unauthorized);
                }
                return Ok(Settlement {
                    receipt: serde_json::from_str(receipt)?,
                    recorded: false,
                });
            }
            run.running()?;
            if let Some(usage) = &report.usage
                && serde_json::to_vec(usage)?.len() > USAGE_LIMIT
            {
                return Err(Error::Invalid("usage report exceeds the limit"));
            }
            let launch = serde_json::from_str(&run.launch)?;
            let progressed: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM activity WHERE kind='issue_transitioned'
                    AND issue_id=?1 AND run_id=?2)",
                params![run.issue, run.id],
                |row| row.get(0),
            )?;
            let outcome = match (progressed, &report.process) {
                (true, _) => "progress",
                (false, ProcessResult::LaunchFailed { .. }) => "launch_failed",
                (false, _) => "stalled",
            };
            let receipt = Receipt {
                run_id: id,
                process: report.process,
                outcome: outcome.into(),
                usage: report.usage.map(|raw| Usage::from_report(raw, &launch)),
            };
            tx.execute(
                "UPDATE runs SET finish=?,receipt=? WHERE id=?",
                params![encoded, serde_json::to_string(&receipt)?, run.id],
            )?;
            if progressed {
                tx.execute("UPDATE issues SET strikes=0 WHERE id=?", [&run.issue])?;
            } else if receipt.outcome == "stalled" {
                tx.execute(
                    "UPDATE issues SET strikes=strikes+1 WHERE id=?",
                    [&run.issue],
                )?;
            }
            finished(tx, &run.id, &run.issue, &run.id)?;
            Ok(Settlement {
                receipt,
                recorded: true,
            })
        })
    }

    pub(crate) fn run_usage<'a>(
        &self,
        user: &str,
        project: Option<&str>,
        issue: impl Into<issues::OwnerIssueOperand<'a>>,
        id: Uuid,
    ) -> Result<IssueUsage> {
        let principal = execution_access::direct_principal(&self.db, &self.keys, user)?;
        let issue = issue.into().resolve_id(&self.db, project)?;
        let (settled, admitted, usage): (bool, bool, Option<String>) = self
            .db
            .query_row(
                "SELECT r.finish IS NOT NULL OR r.recovery IS NOT NULL,
                        r.execution_id IS NOT NULL, json_extract(r.receipt,'$.usage')
                   FROM runs r
                  WHERE r.id=?2 AND r.issue_id IS NULL
                    AND r.runner_user=?4
                    AND EXISTS(SELECT 1 FROM claims c JOIN issues i ON i.id=c.issue_id
                                WHERE c.issue_id=?1 AND c.run_id=r.id
                                  AND (?3 IS NULL OR (i.project_id=?3 AND r.agent_project=?3)))",
                params![issue.to_string(), id.to_string(), project, principal.id()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?
            .ok_or(Error::Missing)?;
        let usage = usage_export::decode_usage(usage.as_deref())?;
        Ok(IssueUsage {
            issue_id: issue,
            run_id: id,
            phase: run_phase(settled, admitted),
            usage_scope: "agent_run",
            usage,
        })
    }

    pub(crate) fn show_run<'a>(
        &self,
        user: &str,
        project: Option<&str>,
        issue: impl Into<issues::OwnerIssueOperand<'a>>,
        id: Uuid,
    ) -> Result<IssueRunHistory> {
        execution_access::direct_principal(&self.db, &self.keys, user)?;
        let issue = issue.into().resolve_id(&self.db, project)?;
        self.require_issue_agent_run(user, project, issue, id)?;
        Ok(IssueRunHistory {
            issue_id: issue,
            run: self.agent_history(user, id)?,
        })
    }

    fn require_issue_agent_run(
        &self,
        user: &str,
        project: Option<&str>,
        issue: Uuid,
        run: Uuid,
    ) -> Result<()> {
        let principal = execution_access::direct_principal(&self.db, &self.keys, user)?;
        let claimed: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM claims c JOIN runs r ON r.id=c.run_id
                            JOIN issues i ON i.id=c.issue_id
                           WHERE c.issue_id=?1 AND c.run_id=?2 AND r.issue_id IS NULL AND r.runner_user=?4
                             AND (?3 IS NULL OR (i.project_id=?3 AND r.agent_project=?3)))",
            params![issue.to_string(), run.to_string(), project, principal.id()],
            |row| row.get(0),
        )?;
        if !claimed {
            return Err(Error::Missing);
        }
        Ok(())
    }

    fn run_view(&self, run: Run) -> Result<IssueBoundAttempt> {
        let mut stmt = self
            .db
            .prepare("SELECT chunk FROM run_logs WHERE run_id=? ORDER BY sequence")?;
        let logs = stmt
            .query_map([&run.id], |r| r.get::<_, String>(0))?
            .map(|s| Ok(serde_json::from_str::<LogChunk>(&s?)?))
            .collect::<Result<Vec<_>>>()?;
        let result = run
            .receipt
            .as_deref()
            .map(serde_json::from_str::<Receipt>)
            .transpose()?;
        Ok(IssueBoundAttempt {
            phase: run.phase(),
            runner: runner_registry::run_runner(&self.db, &run.id)?.to_string(),
            id: run.id,
            launch: serde_json::from_str(&run.launch)?,
            logs,
            result,
            recovery: run.recovery,
            stop_pending: run.stop_pending,
        })
    }

    pub fn show(&self, user: &str, id: Uuid) -> Result<Value> {
        let tx = self.db.unchecked_transaction()?;
        let (project, principal) = self.work_project(user, None)?;
        self.show_in_project_as(&tx, project, id, principal.id())
    }

    #[cfg(test)]
    pub(crate) fn show_in_project(&self, project: &str, id: Uuid) -> Result<Value> {
        let tx = self.db.unchecked_transaction()?;
        self.show_in_project_as(&tx, project, id, "user")
    }

    pub(crate) fn show_in_project_as(
        &self,
        tx: &Transaction<'_>,
        project: &str,
        id: Uuid,
        viewer: &str,
    ) -> Result<Value> {
        // Retain the existing JSON object ordering on the wire.
        Ok(serde_json::to_value(
            self.owner_issue_detail(tx, project, id, viewer)?,
        )?)
    }

    fn owner_issue_detail(
        &self,
        tx: &Transaction<'_>,
        project: &str,
        id: Uuid,
        viewer: &str,
    ) -> Result<OwnerIssueDetail> {
        let issue = id.to_string();
        let (
            number,
            title,
            description,
            version,
            strikes,
            state,
            entry,
            duplicate,
            revision,
            kind,
            state_name,
            workflow,
            workflow_name,
            manually_parked,
        ) = tx.query_row(
                "SELECT i.number,i.task,i.description,i.version,i.strikes,i.workflow_state,i.state_entry_version,
                        i.duplicate_of,h.revision,s.kind,s.name,i.workflow_id,d.name,i.manually_parked
                 FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id
                 JOIN workflow_definitions d ON d.revision=h.revision
                 LEFT JOIN workflow_states s ON (s.revision,s.id)=(h.revision,i.workflow_state)
                 WHERE i.id=? AND i.project_id=?",
                params![issue, project],
                |r| {
                    Ok((
                        r.get::<_, u64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, u64>(3)?,
                        r.get::<_, u32>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, Option<i64>>(6)?,
                        r.get::<_, Option<String>>(7)?,
                        r.get::<_, u32>(8)?,
                        r.get::<_, Option<String>>(9)?,
                        r.get::<_, Option<String>>(10)?,
                        r.get::<_, String>(11)?,
                        r.get::<_, String>(12)?,
                        r.get::<_, bool>(13)?,
                    ))
                },
            )
            .optional()?
            .ok_or(Error::Missing)?;
        let (parent, children, children_truncated) = blockers::family(tx, &issue)?;
        let blockers = blockers::direct(tx, &issue)?;
        let (blocks, blocks_truncated) = blockers::direct_dependents(tx, &issue)?;
        let run = tx.query_row(
                "SELECT id,issue_id,execution_id,launch,finish,receipt,recovery,stop_pending FROM runs WHERE issue_id=?1 AND EXISTS(SELECT 1 FROM runners r WHERE r.id=runs.runner AND r.owner=?2) ORDER BY rowid DESC LIMIT 1",
                params![issue,viewer],
                Run::from_row,
            )
            .optional()?;
        let done = kind.as_deref() == Some("terminal");
        let work = kind.as_deref() == Some("active");
        let proposal = proposals::proposal(tx, &issue)?;
        let retryable = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM resumable_issues WHERE id=?)",
            [&issue],
            |r| r.get::<_, bool>(0),
        )?;
        let runner = match run.as_ref() {
            Some(run) => Some(runner_registry::run_runner(tx, &run.id)?),
            None => runner_registry::only_id(tx, viewer)?,
        }
        .map(|id| id.to_string());
        let held_run = tx.query_row(
            "SELECT id FROM runs WHERE runner=? AND stop_pending=1 AND (finish IS NOT NULL OR recovery IS NOT NULL) ORDER BY id LIMIT 1",
             [runner.as_deref()], |r|r.get::<_,String>(0)).optional()?;
        let retry_after = tx.query_row(
            "SELECT max(retry_after) FROM runs WHERE runner=?",
            [runner.as_deref()],
            |r| r.get::<_, Option<i64>>(0),
        )?;
        let mut hold = if run
            .as_ref()
            .map_or(work, |attempt| attempt.stop_pending || (!done && retryable))
        {
            held_run
                .map(|id| format!("awaiting verified local stop for run {id}"))
                .or_else(|| retry_after.map(|end| format!("runner backoff until {end}")))
        } else {
            None
        };
        let mut previous = Vec::new();
        let mut status = if done {
            "idle"
        } else if !work {
            "backlog"
        } else {
            "waiting"
        };
        let mut view = None;
        if let Some(run) = run {
            let mut past = tx.prepare(
                "SELECT id, recovery, launch, receipt FROM runs WHERE issue_id=? AND id!=? ORDER BY rowid",
            )?;
            for row in past.query_map(params![issue, run.id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })? {
                let (id, recovery, launch, receipt) = row?;
                let result = receipt
                    .as_deref()
                    .map(serde_json::from_str::<Receipt>)
                    .transpose()?;
                previous.push(PreviousAttempt {
                    id,
                    recovery,
                    result,
                    launch: serde_json::from_str(&launch)?,
                });
            }
            status = match run.phase() {
                "settled" if kind.as_deref() == Some("backlog") => "backlog",
                "settled" if !done && retryable => "waiting",
                "settled" => "idle",
                phase => phase,
            };
            view = Some(self.run_view(run)?);
        }
        let (route, agent_hold) = if work {
            self.route_diagnostics(
                tx,
                id,
                project,
                &workflow,
                state.as_deref().ok_or(Error::InvalidActivity)?,
            )?
        } else {
            (agent_routes::RouteView::Ineligible, None)
        };
        // The legacy hold can describe a single runner owned by the viewer.
        // It does not block an actor or another eligible runner from acting.
        let pickup_hold_reason = if work && restore::identity(tx)?.is_some() {
            Some("restore_hold".into())
        } else if matches!(
            &route,
            agent_routes::RouteView::Routed {
                destination: shunt_policy::Destination::Agent { .. },
                ..
            }
        ) || agent_hold == Some("project_archived")
        {
            agent_hold.map(str::to_owned)
        } else {
            None
        };
        let route_hold = match &route {
            agent_routes::RouteView::Held(reason) => Some(reason.legacy_reason()),
            _ => None,
        };
        if let Some(reason) = agent_hold.or(route_hold) {
            status = match reason {
                "repository_declaration_invalid" | "repository_unavailable" => {
                    "repository_unavailable"
                }
                _ => "ready",
            };
            if hold.is_none() {
                hold = Some(reason.into());
            }
        }
        let evidence = tx.query_row(
            "SELECT a.sequence,a.actor,a.action,a.from_entry_version,a.issue_version,a.workflow_revision
             FROM activity a WHERE a.sequence=(
                 SELECT sequence FROM transition_evidence WHERE issue=? ORDER BY sequence DESC LIMIT 1
             )",
            [&issue],
            |r| Ok((r.get::<_, i64>(0)?, TransitionEvidence {
                actor: r.get(1)?,
                action: r.get(2)?,
                from_entry_version: r.get(3)?,
                issue_version: r.get(4)?,
                workflow_revision: r.get(5)?,
                artifacts: Vec::new(),
            })),
        ).optional()?;
        let evidence = if let Some((sequence, mut transition)) = evidence {
            let mut pins = tx.prepare(
                "SELECT coalesce(f.id,d.id),coalesce(f.name,d.name),
                        coalesce(f.kind,'folder'),f.content_type
                 FROM transition_evidence e
                 LEFT JOIN artifact_versions f ON f.id=e.file_id
                 LEFT JOIN artifact_folders d ON d.id=e.folder_id
                 WHERE e.sequence=? ORDER BY e.position",
            )?;
            transition.artifacts = pins
                .query_map([sequence], |r| {
                    Ok(PinnedArtifact {
                        version_id: r.get(0)?,
                        name: r.get(1)?,
                        kind: artifacts::stored_kind(r, 2)?,
                        content_type: r.get(3)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Some(transition)
        } else {
            None
        };
        let claim = tx.query_row(
            "SELECT id,run_id,state_entry FROM claims WHERE issue_id=? AND outcome IS NULL AND state_entry=?",
            params![issue,entry],
            IssueClaim::from_row,
        ).optional()?;
        let rejected = proposal.as_ref().is_some_and(|p| p.decision == "rejected");
        let effective = IssueStatusInput {
            quarantined: state.is_none(),
            category: match kind.as_deref() {
                Some("terminal") => StateCategory::Terminal,
                Some("active") => StateCategory::Active,
                _ => StateCategory::Backlog,
            },
            has_live_claim: claim.is_some(),
            has_effective_blocker: blockers.iter().any(blockers::Blocker::holds),
            parked: manually_parked || strikes >= STALL_LIMIT.get(),
        }
        .effective_status();
        match effective {
            IssueStatus::Quarantined => {
                (status, hold) = if rejected {
                    ("rejected", Some("proposal rejected".into()))
                } else {
                    ("quarantined", Some("pending supervisor review".into()))
                };
            }
            IssueStatus::Claimed => (status, hold) = ("claimed", None),
            _ if duplicate.is_some() && status != "running" => {
                status = "duplicate";
                hold = duplicate
                    .as_ref()
                    .map(|target| format!("duplicate of {target}"));
            }
            IssueStatus::Blocked if status != "running" => {
                status = "blocked";
                hold = Some("open direct prerequisite".into());
            }
            IssueStatus::Parked => {
                status = "parked";
                hold = Some(
                    if manually_parked {
                        "manual_park"
                    } else {
                        "retry_parked"
                    }
                    .into(),
                );
            }
            _ => {}
        }
        let recent_claims = tx
            .prepare(
                "SELECT c.id,c.run_id,c.state_entry,c.outcome
             FROM claims c WHERE c.issue_id=? ORDER BY c.rowid DESC LIMIT 32",
            )?
            .query_map([&issue], |row| {
                Ok(RecentIssueClaim {
                    claim: IssueClaim::from_row(row)?,
                    outcome: row.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(OwnerIssueDetail {
            proposal,
            duplicate_of: duplicate,
            parent,
            children,
            children_truncated,
            blockers,
            blocks,
            blocks_truncated,
            issue_id: id,
            number,
            title,
            description,
            version,
            strikes,
            previous_attempts: previous,
            workflow_state: state,
            workflow_id: workflow,
            workflow_name,
            workflow_state_name: state_name,
            workflow_state_category: kind.clone(),
            workflow_state_kind: kind,
            state_entry_version: entry,
            workflow_revision: revision,
            status,
            hold_reason: hold,
            effective_status: effective,
            route: route.into(),
            pickup_hold_reason,
            manually_parked,
            claim,
            recent_claims,
            run: view,
            transition_evidence: evidence,
        })
    }
}

struct Run {
    id: String,
    #[cfg(test)]
    issue: String,
    execution: Option<String>,
    launch: String,
    finish: Option<String>,
    receipt: Option<String>,
    recovery: Option<String>,
    stop_pending: bool,
}

fn run_phase(settled: bool, admitted: bool) -> &'static str {
    if settled {
        "settled"
    } else if admitted {
        "running"
    } else {
        "assigned"
    }
}

impl Run {
    fn phase(&self) -> &'static str {
        run_phase(
            self.finish.is_some() || self.recovery.is_some(),
            self.execution.is_some(),
        )
    }

    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            #[cfg(test)]
            issue: row.get(1)?,
            execution: row.get(2)?,
            launch: row.get(3)?,
            finish: row.get(4)?,
            receipt: row.get(5)?,
            recovery: row.get(6)?,
            stop_pending: row.get(7)?,
        })
    }

    #[cfg(test)]
    fn launch_in_current_entry(&self, db: &Connection) -> Result<Option<Launch>> {
        let launch: Launch = serde_json::from_str(&self.launch)?;
        let current: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM issues i JOIN workflow_definitions d ON d.workflow_id=i.workflow_id
                WHERE i.id=? AND i.id=? AND d.revision=?
                AND workflow_state=? AND state_entry_version=?)",
            params![
                self.issue,
                launch.issue_id.to_string(),
                launch.workflow_revision,
                launch.workflow_state.as_str(),
                launch.state_entry_version
            ],
            |r| r.get(0),
        )?;
        Ok(current.then_some(launch))
    }

    #[cfg(test)]
    fn current_entry(&self, db: &Connection) -> Result<Launch> {
        self.launch_in_current_entry(db)?
            .ok_or(Error::Conflict("run has left its workflow entry"))
    }

    #[cfg(test)]
    fn require_execution(&self, execution: Uuid) -> Result<()> {
        match self.execution.as_deref() {
            None => Err(Error::Conflict("start acknowledgement required")),
            Some(stored) if stored == execution.to_string() => Ok(()),
            Some(_) => Err(Error::Unauthorized),
        }
    }

    #[cfg(test)]
    fn running(&self) -> Result<()> {
        if self.finish.is_some() {
            return Err(Error::Unauthorized);
        }
        if self.execution.is_none() {
            return Err(Error::Conflict("start acknowledgement required"));
        }
        Ok(())
    }
}

fn parse_id(value: &str) -> Result<Uuid> {
    Uuid::parse_str(value).map_err(|_| Error::Invalid("invalid stored identifier"))
}

pub(crate) fn changed(
    tx: &Transaction<'_>,
    kind: &str,
    actor: &str,
    issue: &str,
    run: &str,
) -> Result<()> {
    tx.execute("UPDATE issues SET version=version+1 WHERE id=?", [issue])?;
    event(tx, kind, actor, issue, Some(run))
}

pub(crate) fn finished(tx: &Transaction<'_>, actor: &str, issue: &str, run: &str) -> Result<()> {
    changed(tx, "run_finished", actor, issue, run)?;
    record_settlement(tx, run, tx.last_insert_rowid())
}

fn record_settlement(tx: &Transaction<'_>, run: &str, sequence: i64) -> Result<()> {
    let updated = tx.execute(
        "UPDATE runs SET settlement_timestamp=a.timestamp,settlement_sequence=a.sequence
         FROM activity a WHERE runs.id=?1 AND a.sequence=?2 AND settlement_sequence IS NULL
         AND (finish IS NOT NULL OR recovery IS NOT NULL)
         AND ((a.issue_id IS runs.issue_id AND a.run_id=runs.id) OR EXISTS(
             SELECT 1 FROM activity_related p WHERE p.sequence=a.sequence
             AND p.issue_id=runs.issue_id AND p.run_id=runs.id))",
        params![run, sequence],
    )?;
    if updated != 1 {
        return Err(Error::InvalidActivity);
    }
    Ok(())
}

/// Preserve only a current observation for an edit that changes no Rego input.
fn preserve_route_version(tx: &Transaction<'_>, issue: &str, version: i64) -> Result<()> {
    tx.execute(
        "UPDATE agent_routes SET issue_version=?2
         WHERE issue_id=?1 AND EXISTS(
           SELECT 1 FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id
           JOIN routing_policy p ON p.singleton=1 WHERE i.id=?1 AND p.source IS NOT NULL
           AND (agent_routes.issue_version,agent_routes.state_entry_version,agent_routes.project_id,
                agent_routes.workflow_id,agent_routes.state_id,agent_routes.workflow_revision,agent_routes.policy_revision)
            =(i.version,i.state_entry_version,i.project_id,i.workflow_id,i.workflow_state,h.revision,p.revision)
         )",
        params![issue,version],
    )?;
    Ok(())
}

fn event(
    tx: &Transaction<'_>,
    kind: &str,
    actor: &str,
    issue: &str,
    run: Option<&str>,
) -> Result<()> {
    tx.execute(
        "INSERT INTO activity(kind,actor,issue_id,run_id,workflow_state,issue_version)
        SELECT ?,?,id,?,workflow_state,version FROM issues WHERE id=?",
        params![kind, actor, run, issue],
    )?;
    Ok(())
}

#[cfg(test)]
mod recovery_tests;
#[cfg(test)]
pub(crate) use recovery_tests::project_backup_source;

#[cfg(test)]
mod agent_tests;

#[cfg(test)]
mod migration_tests {
    use super::*;

    fn released(path: &Path) -> anyhow::Result<()> {
        let mut db = Connection::open(path)?;
        let mut tx = db.transaction()?;
        bootstrap_v91(&mut tx)?;
        for number in 1..=2 {
            let id = Uuid::from_u128(number as u128).to_string();
            tx.execute(
                "INSERT INTO issues(number,id,request_id,task,create_task)
                        VALUES(?1,?2,?3,'release fixture','release fixture')",
                params![number, id, Uuid::new_v4().to_string()],
            )?;
            execution_access::initialize_issue(&tx, &id, Some("user"))?;
            event(&tx, "issue_created", "user", &id, None)?;
        }
        tx.execute(
            "INSERT INTO issue_blockers VALUES(?,?)",
            params![
                Uuid::from_u128(1).to_string(),
                Uuid::from_u128(2).to_string()
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn open(path: &Path) -> anyhow::Result<Store> {
        Store::open(
            path,
            Keys::new(&"ab".repeat(32), "test-user", "test-runner", None)?,
            None,
        )
    }

    #[test]
    fn v049_upgrade_preserves_issues_and_matches_a_fresh_store() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("release.db");
        released(&path)?;
        let fresh = schema_reference()?;
        let old = Connection::open(&path)?;
        assert!(crate::backup::validate(&old, &fresh).is_err());
        assert_eq!(startup_schema(&old)?, 91);
        drop(old);
        for _ in 0..2 {
            let store = open(&path)?;
            let db = &store.db;
            assert_eq!(startup_schema(db)?, 92);
            assert_eq!(crate::backup::objects(db)?, crate::backup::objects(&fresh)?);
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM issues WHERE task='release fixture'",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                2
            );
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM direct_blockers WHERE kind='explicit' AND NOT complete",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                1
            );
            assert_eq!(
                db.query_row("SELECT count(*) FROM issue_parents", [], |r| r
                    .get::<_, i64>(0))?,
                0
            );
            crate::backup::validate(db, &fresh)?;
        }
        Ok(())
    }

    #[test]
    fn unsupported_or_invalid_upgrade_rolls_back() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        for (sql, version) in [
            ("PRAGMA user_version=90", 90),
            ("PRAGMA user_version=93", 93),
            ("CREATE TABLE unexpected(v TEXT)", 91),
            ("DELETE FROM recovery_clock", 91),
        ] {
            let path = dir.path().join(Uuid::new_v4().to_string());
            released(&path)?;
            let db = Connection::open(&path)?;
            db.execute_batch(sql)?;
            let before = crate::backup::objects(&db)?;
            drop(db);
            assert!(open(&path).is_err(), "{sql}");
            let db = Connection::open(&path)?;
            assert_eq!(
                db.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))?,
                version
            );
            assert_eq!(crate::backup::objects(&db)?, before);
        }
        Ok(())
    }
}
