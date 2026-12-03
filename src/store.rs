pub(crate) mod activity;
pub(crate) mod actor_activity;
mod artifacts;
mod blockers;
mod comments;
pub(crate) mod definitions;
pub(crate) mod dispatch;
pub(crate) mod folders;
mod guidance;
mod issues;
mod pending_cancel;
mod proposals;
pub(crate) mod restore;
mod transitions;
pub(crate) mod usage_export;

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use shunt::protocol::*;
use shunt::runner_declaration::RunnerConnection;
use shunt::workflow::{Definition, WORKFLOW_REVISION, WorkflowStateId};
use uuid::Uuid;

use crate::{auth::Keys, recovery};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid credentials or run authority")]
    Unauthorized,
    #[error("issue not found")]
    Missing,
    #[error("artifact version or name not found for this issue")]
    MissingArtifact,
    #[error("{0}")]
    Conflict(&'static str),
    #[error("{0}")]
    Invalid(&'static str),
    #[error("frozen runner capability is currently unavailable")]
    CapabilityUnavailable,
    #[error("invalid stored activity")]
    InvalidActivity,
    #[error("database operation failed")]
    Database(#[from] rusqlite::Error),
    #[error("invalid stored record")]
    Json(#[from] serde_json::Error),
}
type Result<T> = std::result::Result<T, Error>;

const RUNNER_ID: &str = "runner";
pub(crate) const USAGE_SETTLEMENT_SCHEMA: u32 = 18;
pub(crate) const COMMENT_SCHEMA: u32 = 19;
pub(crate) const PENDING_CANCELLATION_SCHEMA: u32 = 20;
pub(crate) const WORKFLOW_EVENT_SCHEMA: u32 = 21;
pub(crate) const WORKFLOW_HEAD_SCHEMA: u32 = 22;

enum RunAccess {
    Read,
    Start(Uuid),
    Report(Uuid),
}

pub struct Settlement {
    pub receipt: Receipt,
    pub recorded: bool,
}

pub struct Store {
    db: Connection,
    clock: Box<dyn Fn() -> i64 + Send>,
    dispatch_changed: bool,
    connection: RunnerConnection,
    keys: Keys,
    repository: std::result::Result<Repository, String>,
    guidance: String,
}

/// Build the current durable schema without initializing server or execution state.
pub(crate) fn schema_reference() -> anyhow::Result<Connection> {
    let mut db = Connection::open_in_memory()?;
    db.execute_batch("PRAGMA foreign_keys=OFF")?;
    let tx = db.transaction()?;
    migrate_schema(&tx)?;
    tx.commit()?;
    Ok(db)
}

pub(crate) fn migrate_schema(tx: &Transaction<'_>) -> anyhow::Result<()> {
    let version: u32 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
    anyhow::ensure!(
        version <= WORKFLOW_HEAD_SCHEMA,
        "unsupported Shunt schema version"
    );
    migrate_through_guidance(tx, version)?;
    if version <= 11 {
        tx.execute_batch(include_str!("restore-schema.sql"))?;
    }
    if version <= 12 {
        tx.execute_batch(include_str!("folder-schema.sql"))?;
    }
    if version <= 13 {
        tx.execute_batch(include_str!("action-evidence-schema.sql"))?;
    }
    if version <= 14 {
        tx.execute_batch(include_str!("configured-edges-schema.sql"))?;
        anyhow::ensure!(
            tx.prepare("PRAGMA foreign_key_check")?
                .query([])?
                .next()?
                .is_none(),
            "invalid reference after workflow edge migration"
        );
    }
    if version <= 15 {
        tx.execute_batch(include_str!("actor-activity-schema.sql"))?;
    }
    if version <= 16 {
        tx.execute_batch(include_str!("workflow-reentry-schema.sql"))?;
    }
    if version <= 17 {
        tx.execute_batch(include_str!("usage-settlement-schema.sql"))?;
        anyhow::ensure!(
            tx.query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM runs
                 WHERE (finish IS NOT NULL OR recovery IS NOT NULL) AND settlement_sequence IS NULL)",
                [],
                |row| row.get::<_, bool>(0)
            )?,
            "settled run is missing an unambiguous terminal activity event"
        );
        tx.pragma_update(None, "user_version", USAGE_SETTLEMENT_SCHEMA)?;
    }
    if version <= USAGE_SETTLEMENT_SCHEMA {
        tx.execute_batch(include_str!("issue-comments-schema.sql"))?;
        tx.pragma_update(None, "user_version", COMMENT_SCHEMA)?;
    }
    if version <= COMMENT_SCHEMA {
        tx.execute_batch(include_str!("pending-cancellation-schema.sql"))?;
        tx.pragma_update(None, "user_version", PENDING_CANCELLATION_SCHEMA)?;
    }
    if version <= PENDING_CANCELLATION_SCHEMA {
        tx.execute_batch(include_str!("workflow-event-schema.sql"))?;
        tx.pragma_update(None, "user_version", WORKFLOW_EVENT_SCHEMA)?;
    }
    if version <= WORKFLOW_EVENT_SCHEMA {
        actor_activity::verify_pinned_provenance(tx)?;
        definitions::verify_pinned_references(tx)?;
        tx.execute_batch(include_str!("workflow-head-schema.sql"))?;
        anyhow::ensure!(
            tx.prepare("PRAGMA foreign_key_check")?
                .query([])?
                .next()?
                .is_none(),
            "invalid reference after workflow identity migration"
        );
        definitions::verify_heads(tx)?;
        actor_activity::verify_provenance(tx)?;
        tx.pragma_update(None, "user_version", WORKFLOW_HEAD_SCHEMA)?;
    }
    restore::identity(tx)?;
    Ok(())
}

pub(crate) fn previous_schema_reference(version: u32) -> anyhow::Result<Connection> {
    let mut db = Connection::open_in_memory()?;
    db.execute_batch("PRAGMA foreign_keys=OFF")?;
    let tx = db.transaction()?;
    migrate_through_guidance(&tx, 0)?;
    if version >= 12 {
        tx.execute_batch(include_str!("restore-schema.sql"))?;
    }
    if version >= 13 {
        tx.execute_batch(include_str!("folder-schema.sql"))?;
    }
    if version >= 14 {
        tx.execute_batch(include_str!("action-evidence-schema.sql"))?;
    }
    if version >= 15 {
        tx.execute_batch(include_str!("configured-edges-schema.sql"))?;
    }
    if version >= 16 {
        tx.execute_batch(include_str!("actor-activity-schema.sql"))?;
    }
    if version >= 17 {
        tx.execute_batch(include_str!("workflow-reentry-schema.sql"))?;
    }
    if version >= USAGE_SETTLEMENT_SCHEMA {
        tx.execute_batch(include_str!("usage-settlement-schema.sql"))?;
        tx.pragma_update(None, "user_version", USAGE_SETTLEMENT_SCHEMA)?;
    }
    if version >= COMMENT_SCHEMA {
        tx.execute_batch(include_str!("issue-comments-schema.sql"))?;
        tx.pragma_update(None, "user_version", COMMENT_SCHEMA)?;
    }
    if version >= PENDING_CANCELLATION_SCHEMA {
        tx.execute_batch(include_str!("pending-cancellation-schema.sql"))?;
        tx.pragma_update(None, "user_version", PENDING_CANCELLATION_SCHEMA)?;
    }
    if version >= WORKFLOW_EVENT_SCHEMA {
        tx.execute_batch(include_str!("workflow-event-schema.sql"))?;
        tx.pragma_update(None, "user_version", WORKFLOW_EVENT_SCHEMA)?;
    }
    tx.commit()?;
    Ok(db)
}

fn migrate_through_guidance(tx: &Transaction, version: u32) -> anyhow::Result<()> {
    migrate_through_quarantine(tx, version)?;
    if version <= 7 {
        // All claims made before declarations used the single local capacity group.
        tx.execute_batch(
            "ALTER TABLE runs ADD COLUMN capacity_group TEXT NOT NULL DEFAULT 'local';
             PRAGMA user_version=8;",
        )?;
    }
    if version <= 8 {
        tx.execute_batch(include_str!("activation-schema.sql"))?;
    }
    if version <= 9 {
        tx.execute_batch(include_str!("artifacts-schema.sql"))?;
    }
    if version <= 10 {
        tx.execute_batch(include_str!("guidance-schema.sql"))?;
        anyhow::ensure!(
            tx.prepare("PRAGMA foreign_key_check")?
                .query([])?
                .next()?
                .is_none(),
            "invalid references after schema migration"
        );
    }
    Ok(())
}

fn migrate_through_quarantine(tx: &Transaction, version: u32) -> anyhow::Result<()> {
    if version == 0 {
        tx.execute_batch(include_str!("schema.sql"))?;
    }
    if version <= 1 {
        tx.execute_batch(include_str!("recovery-schema.sql"))?;
    }
    if version <= 2 {
        tx.execute_batch(include_str!("workflow-schema.sql"))?;
    }
    if version <= 3 {
        tx.execute_batch(
            "CREATE TABLE routing_policy (
                singleton INTEGER PRIMARY KEY CHECK (singleton=1),
                revision INTEGER NOT NULL CHECK (revision>0), source TEXT NOT NULL
            ) STRICT; PRAGMA user_version=4;",
        )?;
        tx.execute(
            "INSERT INTO routing_policy VALUES(1,1,?)",
            [dispatch::DEFAULT_SOURCE],
        )?;
    }
    if version <= 4 {
        tx.execute_batch(include_str!("blockers-schema.sql"))?;
    }
    if version <= 5 {
        tx.execute_batch(include_str!("duplicates-schema.sql"))?;
    }
    if version <= 6 {
        tx.execute_batch(include_str!("quarantine-schema.sql"))?;
    }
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
        repository: std::result::Result<Repository, String>,
        guidance: String,
        definition: Option<&Definition>,
    ) -> anyhow::Result<Self> {
        let origin = Instant::now();
        let epoch = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
        Self::open_at(
            path,
            keys,
            repository,
            guidance,
            definition,
            Box::new(move || epoch + origin.elapsed().as_secs() as i64),
        )
    }

    fn open_at(
        path: &Path,
        keys: Keys,
        repository: std::result::Result<Repository, String>,
        guidance: String,
        definition: Option<&Definition>,
        clock: Box<dyn Fn() -> i64 + Send>,
    ) -> anyhow::Result<Self> {
        let mut db = Connection::open(path)?;
        // SQLite's table-rebuild procedure disables foreign keys on this
        // exclusive connection, verifies every reference, then enables them.
        db.execute_batch(
            "PRAGMA foreign_keys=OFF; PRAGMA locking_mode=EXCLUSIVE; PRAGMA synchronous=FULL;",
        )?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Exclusive)?;
        migrate_schema(&tx)?;
        definitions::verify(&tx)?;
        definitions::verify_heads(&tx)?;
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
        let mismatch: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM runs WHERE finish IS NULL AND recovery IS NULL AND seed_id != ?)", [keys.fingerprint()], |r|r.get(0))?;
        anyhow::ensure!(
            !mismatch,
            "drain active runs before replacing the server seed"
        );
        tx.commit()?;
        db.execute_batch("PRAGMA foreign_keys=ON")?;
        Ok(Self {
            dispatch_changed: false,
            connection: RunnerConnection::default(),
            clock,
            db,
            keys,
            repository,
            guidance,
        })
    }

    fn sweep_at(&mut self, now: i64) -> Result<bool> {
        let tx = self.db.transaction()?;
        let changes = recovery::expire(&tx, now)?;
        tx.commit()?;
        self.dispatch_changed |= changes;
        Ok(changes)
    }

    pub fn tick(&mut self) -> Result<bool> {
        self.sweep_at((self.clock)())?;
        Ok(std::mem::take(&mut self.dispatch_changed))
    }

    pub fn holds(&self, bearer: &str) -> Result<Vec<String>> {
        self.runner(bearer)?;
        let mut stmt = self
            .db
            .prepare("SELECT id FROM runs WHERE runner=? AND stop_pending=1")?;
        Ok(stmt
            .query_map([RUNNER_ID], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Return the runner directive and whether this observation changed dispatch eligibility.
    pub fn ownership(
        &mut self,
        id: Uuid,
        bearer: &str,
        report: OwnershipReport,
    ) -> Result<(Directive, bool)> {
        self.runner(bearer)?;
        let tx = self.db.transaction()?;
        let now = (self.clock)();
        // Before admission the daemon can ask about a possibly delayed start.
        // After admission only this execution's outstanding stop hold can be reconciled.
        let load = || {
            tx.query_row(
                "SELECT id,issue_id,execution_id,launch,finish,receipt,recovery,stop_pending FROM runs
                 WHERE id=? AND runner=? AND ((execution_id IS NULL AND recovery IS NULL)
                 OR (execution_id=? AND stop_pending=1))",
                params![id.to_string(), RUNNER_ID, report.execution_id.to_string()],
                Run::from_row,
            ).optional()
        };
        let Some(run) = load()? else {
            return Ok((Directive::Stop, false));
        };
        let expired = run.finish.is_none() && run.recovery.is_none() && recovery::expire(&tx, now)?;
        let current = if expired { load()? } else { Some(run) };
        let (directive, changed) = Self::observe(&tx, current, report.observation, now)?;
        tx.commit()?;
        Ok((directive, expired || changed))
    }

    fn observe(
        tx: &Transaction<'_>,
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
            changed(tx, "local_stop_verified", RUNNER_ID, &run.issue, &run.id)?;
        }
        Ok((Directive::Stop, active || stopped))
    }

    pub fn runner(&self, bearer: &str) -> Result<()> {
        self.keys
            .runner(bearer)
            .then_some(())
            .ok_or(Error::Unauthorized)
    }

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
                 FROM runs WHERE id=? AND seed_id=? AND recovery IS NULL",
                params![id.to_string(), self.keys.fingerprint()],
                Run::from_row,
            )
            .optional()
        };
        let run = load()?.ok_or(Error::Unauthorized)?;
        match access {
            RunAccess::Report(execution) => run.require_execution(execution)?,
            RunAccess::Start(execution) if run.execution.is_some() && run.finish.is_none() => {
                run.require_execution(execution)
                    .map_err(|_| Error::Conflict("another executor owns this start"))?;
            }
            RunAccess::Read | RunAccess::Start(_) => (),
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

    pub fn start(&mut self, id: Uuid, key: &str, start: Start) -> Result<()> {
        let connection = self.connection.clone();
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
            if !dispatch::pending_can_start(tx, &connection, &run.id)? {
                return Err(Error::CapabilityUnavailable);
            }
            tx.execute(
                "UPDATE runs SET execution_id=?,owner_deadline=?,stop_pending=1 WHERE id=?",
                params![start.execution_id.to_string(), deadline, run.id],
            )?;
            changed(tx, "run_started", &run.id, &run.issue, &run.id)
        })
    }

    pub fn launch(&mut self, id: Uuid, key: &str) -> Result<Launch> {
        self.with_run(id, key, RunAccess::Read, |tx, run, _| {
            run.running()?;
            restore::allow_work(tx)?;
            run.current_entry(tx)
        })
    }

    pub fn log(&mut self, id: Uuid, key: &str, execution: Uuid, chunk: LogChunk) -> Result<()> {
        self.with_run(id, key, RunAccess::Report(execution), |tx, run, _| {
            run.running()?;
            if chunk.sequence == 0 || chunk.sequence > 128 || chunk.text.len() > LOG_LIMIT {
                return Err(Error::Invalid("log chunk exceeds run limits"));
            }
            let encoded = serde_json::to_string(&chunk)?;
            let existing: Option<String> = tx
                .query_row(
                    "SELECT chunk FROM run_logs WHERE run_id=? AND sequence=?",
                    params![run.id, chunk.sequence],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(existing) = existing {
                return if encoded == existing {
                    Ok(())
                } else {
                    Err(Error::Conflict("different chunk at this sequence"))
                };
            }
            let next: u32 = tx.query_row(
                "SELECT COALESCE(MAX(sequence), 0)+1 FROM run_logs WHERE run_id=?",
                [&run.id],
                |r| r.get(0),
            )?;
            if chunk.sequence != next {
                return Err(Error::Conflict("missing prior log chunk"));
            }
            tx.execute(
                "INSERT INTO run_logs(run_id,sequence,chunk) VALUES (?,?,?)",
                params![run.id, chunk.sequence, encoded],
            )?;
            event(tx, "log_appended", &run.id, &run.issue, Some(&run.id))
        })
    }

    pub fn finish(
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
                return Ok(Settlement {receipt: serde_json::from_str(receipt)?, recorded:false});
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
                    AND issue_id=?1 AND run_id=?2) OR EXISTS(SELECT 1 FROM run_handoffs WHERE run_id=?2)",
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
            Ok(Settlement {receipt,recorded:true})
        })
    }

    pub fn run_usage(&self, user: &str, issue: Uuid, id: Uuid) -> Result<Value> {
        if !self.keys.user(user) {
            return Err(Error::Unauthorized);
        }
        let (settled, admitted, usage): (bool, bool, Option<String>) = self
            .db
            .query_row(
                "SELECT finish IS NOT NULL OR recovery IS NOT NULL, execution_id IS NOT NULL,
                    json_extract(receipt, '$.usage') FROM runs WHERE issue_id=? AND id=?",
                params![issue.to_string(), id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?
            .ok_or(Error::Missing)?;
        let usage = usage_export::decode_usage(usage.as_deref())?;
        Ok(
            json!({"issue_id":issue, "run_id":id, "phase":run_phase(settled, admitted), "usage":usage}),
        )
    }

    pub fn show_run(&self, user: &str, issue: Uuid, id: Uuid) -> Result<Value> {
        if !self.keys.user(user) {
            return Err(Error::Unauthorized);
        }
        let run = self
            .db
            .query_row(
                "SELECT id,issue_id,execution_id,launch,finish,receipt,recovery,stop_pending
             FROM runs WHERE issue_id=? AND id=?",
                params![issue.to_string(), id.to_string()],
                Run::from_row,
            )
            .optional()?
            .ok_or(Error::Missing)?;
        Ok(json!({"issue_id":run.issue, "run":self.run_view(&run)?}))
    }

    fn run_view(&self, run: &Run) -> Result<Value> {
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
        Ok(json!({
            "id": run.id,
            "handoff": proposals::handoff(&self.db,&run.id)?,
            "runner": RUNNER_ID,
            "phase": run.phase(),
            "launch": serde_json::from_str::<Launch>(&run.launch)?,
            "logs": logs,
            "result": result,
            "recovery": run.recovery,
            "stop_pending": run.stop_pending,
        }))
    }

    pub fn show(&self, user: &str, id: Uuid) -> Result<Value> {
        if !self.keys.user(user) {
            return Err(Error::Unauthorized);
        }
        let issue = id.to_string();
        let (number, task, version, strikes, state, entry, duplicate, revision, kind) = self
            .db
            .query_row(
                "SELECT i.number,i.task,i.version,i.strikes,i.workflow_state,i.state_entry_version,
                        i.duplicate_of,h.revision,s.kind
                 FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id
                 LEFT JOIN workflow_states s ON (s.revision,s.id)=(h.revision,i.workflow_state)
                 WHERE i.id=?",
                [&issue],
                |r| {
                    Ok((
                        r.get::<_, u64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, u64>(2)?,
                        r.get::<_, u32>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<i64>>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, u32>(7)?,
                        r.get::<_, Option<String>>(8)?,
                    ))
                },
            )
            .optional()?
            .ok_or(Error::Missing)?;
        let blockers = blockers::direct(&self.db, &issue)?;
        let (blocks, blocks_truncated) = blockers::direct_dependents(&self.db, &issue)?;
        let run = self
            .db
            .query_row(
                "SELECT id,issue_id,execution_id,launch,finish,receipt,recovery,stop_pending FROM runs WHERE issue_id=? ORDER BY rowid DESC LIMIT 1",
                [&issue],
                Run::from_row,
            )
            .optional()?;
        let done = kind.as_deref() == Some("terminal");
        let work = kind.as_deref() == Some("work");
        let proposal = proposals::proposal(&self.db, &issue)?;
        let retryable = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM resumable_issues WHERE id=?)",
            [&issue],
            |r| r.get::<_, bool>(0),
        )?;
        let repository_hold = self
            .repository
            .as_ref()
            .err()
            .filter(|_| work && (run.is_none() || retryable))
            .cloned();
        let held_run = self.db.query_row(
            "SELECT id FROM runs WHERE runner=? AND stop_pending=1 AND (finish IS NOT NULL OR recovery IS NOT NULL)",
            [RUNNER_ID], |r|r.get::<_,String>(0)).optional()?;
        let retry_after = self.db.query_row(
            "SELECT max(retry_after) FROM runs WHERE runner=?",
            [RUNNER_ID],
            |r| r.get::<_, Option<i64>>(0),
        )?;
        let mut hold = if run
            .as_ref()
            .map_or(work, |attempt| attempt.stop_pending || (!done && retryable))
        {
            held_run
                .map(|id| format!("awaiting verified local stop for run {id}"))
                .or_else(|| retry_after.map(|end| format!("runner backoff until {end}")))
                .or_else(|| repository_hold.clone())
        } else {
            None
        };
        let mut previous = Vec::new();
        let mut status = if done {
            "idle"
        } else if !work {
            "external_wait"
        } else if repository_hold.is_some() {
            "repository_unavailable"
        } else {
            "waiting"
        };
        let mut view = Value::Null;
        if let Some(run) = run {
            let mut past = self.db.prepare(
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
                previous.push(json!({
                    "id": id,
                    "recovery": recovery,
                    "result": result,
                    "handoff": proposals::handoff(&self.db, &id)?,
                    "launch": serde_json::from_str::<Launch>(&launch)?,
                }));
            }
            status = match run.phase() {
                "settled" if kind.as_deref() == Some("external_wait") => "external_wait",
                "settled" if !done && retryable && repository_hold.is_some() => {
                    "repository_unavailable"
                }
                "settled" if !done && retryable => "waiting",
                "settled" => "idle",
                phase => phase,
            };
            if work && pending_cancel::parked(&self.db, &run)? {
                status = "parked";
                hold = Some("assignment canceled by owner; resume to allow routing".into());
            }
            view = self.run_view(&run)?;
        }
        if work && let Some(reason) = self.routing_hold(&issue)? {
            status = if reason == "routing_error" {
                "routing_error"
            } else {
                "waiting"
            };
            if reason == "routing_error" {
                hold = Some("policy evaluation failed or returned no valid choices".into());
            } else if reason == "guidance_too_large" {
                hold = Some("required guidance exceeds 8192 bytes".into());
            } else if hold.is_none() {
                hold = Some("no eligible runner capacity".into());
            }
        }
        if status != "running" && blockers.iter().any(blockers::Blocker::holds) {
            status = "blocked";
            if hold.is_none() {
                hold = Some("open direct prerequisite".into());
            }
        }
        if status != "running"
            && let Some(target) = &duplicate
        {
            status = "duplicate";
            hold = Some(format!("duplicate of {target}"));
        }
        if state.is_none() {
            let rejected = proposal
                .as_ref()
                .is_some_and(|p| p["decision"] == "rejected");
            status = if rejected { "rejected" } else { "quarantined" };
            hold = Some(
                if rejected {
                    "proposal rejected"
                } else {
                    "pending supervisor review"
                }
                .into(),
            );
        }
        let evidence = self.db.query_row(
            "SELECT a.actor,a.action,a.from_entry_version,a.issue_version,a.workflow_revision,
                coalesce(f.id,d.id),coalesce(f.name,d.name),CASE WHEN e.file_id IS NULL THEN 'folder' ELSE 'file' END
             FROM activity a JOIN transition_evidence e USING(sequence)
             LEFT JOIN artifact_versions f ON f.id=e.file_id LEFT JOIN artifact_folders d ON d.id=e.folder_id
             WHERE e.issue=? ORDER BY e.sequence DESC LIMIT 1",
            [&issue], |r| Ok(json!({"actor":r.get::<_,String>(0)?, "action":r.get::<_,String>(1)?,
                "from_entry_version":r.get::<_,i64>(2)?, "issue_version":r.get::<_,i64>(3)?,
                "workflow_revision":r.get::<_,u32>(4)?, "version_id":r.get::<_,String>(5)?,
                "name":r.get::<_,String>(6)?, "kind":r.get::<_,String>(7)?}))).optional()?;
        let mut view = json!({
            "proposal":proposal,
            "duplicate_of": duplicate,
            "blockers": blockers,
            "blocks": blocks,
            "blocks_truncated": blocks_truncated,
            "issue_id": id,
            "number": number,
            "task": task,
            "version": version,
            "strikes": strikes,
            "previous_attempts": previous,
            "workflow_state": state,
            "state_entry_version": entry,
            "workflow_revision": revision,
            "status": status,
            "hold_reason": hold,
            "run": view,
        });
        if let Some(evidence) = evidence {
            view["transition_evidence"] = evidence;
        }
        Ok(view)
    }
}

struct Run {
    id: String,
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
            issue: row.get(1)?,
            execution: row.get(2)?,
            launch: row.get(3)?,
            finish: row.get(4)?,
            receipt: row.get(5)?,
            recovery: row.get(6)?,
            stop_pending: row.get(7)?,
        })
    }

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

    fn current_entry(&self, db: &Connection) -> Result<Launch> {
        self.launch_in_current_entry(db)?
            .ok_or(Error::Conflict("run has left its workflow entry"))
    }

    fn require_execution(&self, execution: Uuid) -> Result<()> {
        match self.execution.as_deref() {
            None => Err(Error::Conflict("start acknowledgement required")),
            Some(stored) if stored == execution.to_string() => Ok(()),
            Some(_) => Err(Error::Unauthorized),
        }
    }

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
         AND ((a.issue_id=runs.issue_id AND a.run_id=runs.id) OR EXISTS(
             SELECT 1 FROM activity_related p WHERE p.sequence=a.sequence
             AND p.issue_id=runs.issue_id AND p.run_id=runs.id))",
        params![run, sequence],
    )?;
    if updated != 1 {
        return Err(Error::InvalidActivity);
    }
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
