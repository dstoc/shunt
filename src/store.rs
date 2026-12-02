mod transitions;

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use shunt::protocol::*;
use shunt::routing::{self, ModelEffort, RunnerCapacity, Selection};
use shunt::workflow::{WORKFLOW_REVISION, WorkflowStateId};
use uuid::Uuid;

use crate::{auth::Keys, recovery};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid credentials or run authority")]
    Unauthorized,
    #[error("issue not found")]
    Missing,
    #[error("{0}")]
    Conflict(&'static str),
    #[error("{0}")]
    Invalid(&'static str),
    #[error("database operation failed")]
    Database(#[from] rusqlite::Error),
    #[error("invalid stored record")]
    Json(#[from] serde_json::Error),
}
type Result<T> = std::result::Result<T, Error>;

const RUNNER_ID: &str = "runner";

pub struct Store {
    db: Connection,
    clock: Box<dyn Fn() -> i64 + Send>,
    dispatch_changed: bool,
    keys: Keys,
    repository: std::result::Result<Repository, String>,
    guidance: String,
}

impl Store {
    pub fn open(
        path: &Path,
        keys: Keys,
        repository: std::result::Result<Repository, String>,
        guidance: String,
    ) -> anyhow::Result<Self> {
        let origin = Instant::now();
        let epoch = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
        Self::open_at(
            path,
            keys,
            repository,
            guidance,
            Box::new(move || epoch + origin.elapsed().as_secs() as i64),
        )
    }

    fn open_at(
        path: &Path,
        keys: Keys,
        repository: std::result::Result<Repository, String>,
        guidance: String,
        clock: Box<dyn Fn() -> i64 + Send>,
    ) -> anyhow::Result<Self> {
        let mut db = Connection::open(path)?;
        // SQLite's table-rebuild procedure disables foreign keys on this
        // exclusive connection, verifies every reference, then enables them.
        db.execute_batch(
            "PRAGMA foreign_keys=OFF; PRAGMA locking_mode=EXCLUSIVE; PRAGMA synchronous=FULL;",
        )?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Exclusive)?;
        let version: u32 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version == 0 {
            tx.execute_batch(include_str!("schema.sql"))?;
        }
        if version <= 1 {
            tx.execute_batch(include_str!("recovery-schema.sql"))?;
        }
        match version {
            0..=2 => {
                tx.execute_batch(include_str!("workflow-schema.sql"))?;
                anyhow::ensure!(
                    tx.prepare("PRAGMA foreign_key_check")?
                        .query([])?
                        .next()?
                        .is_none(),
                    "invalid references after migration"
                );
            }
            3 => (),
            _ => anyhow::bail!("unsupported Shunt schema version"),
        }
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
            clock,
            db,
            keys,
            repository,
            guidance,
        })
    }

    pub fn create(&mut self, user: &str, request: CreateIssue) -> Result<Created> {
        if !self.keys.user(user) {
            return Err(Error::Unauthorized);
        }
        if request.task.trim().is_empty() || request.task.len() > 8192 {
            return Err(Error::Invalid("task must contain 1 to 8192 bytes"));
        }
        let tx = self.db.transaction()?;
        let existing = tx
            .query_row(
                "SELECT id, task FROM issues WHERE request_id=?",
                [request.request_id.to_string()],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        if let Some((id, task)) = existing {
            if task != request.task {
                return Err(Error::Conflict(
                    "request ID already used for a different task",
                ));
            }
            return Ok(Created {
                issue_id: parse_id(&id)?,
            });
        }
        let id = Uuid::new_v4();
        tx.execute(
            "INSERT INTO issues(id,request_id,task) VALUES (?,?,?)",
            params![id.to_string(), request.request_id.to_string(), request.task],
        )?;
        event(&tx, "issue_created", "user", &id.to_string(), None)?;
        tx.commit()?;
        Ok(Created { issue_id: id })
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

    pub fn ownership(
        &mut self,
        id: Uuid,
        bearer: &str,
        report: OwnershipReport,
    ) -> Result<Directive> {
        self.runner(bearer)?;
        let tx = self.db.transaction()?;
        let now = (self.clock)();
        let expired = recovery::expire(&tx, now)?;
        let run = tx.query_row(
            "SELECT id,issue_id,execution_id,launch,finish,receipt,recovery,stop_pending FROM runs WHERE id=? AND runner=?",
            params![id.to_string(),RUNNER_ID], Run::from_row).optional()?;
        let directive = Self::observe(&tx, run, report, now)?;
        tx.commit()?;
        self.dispatch_changed |= expired;
        Ok(directive)
    }

    fn observe(
        tx: &Transaction<'_>,
        run: Option<Run>,
        report: OwnershipReport,
        now: i64,
    ) -> Result<Directive> {
        let Some(run) = run else {
            return Ok(Directive::Stop);
        };
        if run.execution.is_none() && run.recovery.is_none() {
            // A delayed start can still admit this nonce. Do not acknowledge
            // its stop until admission or the assignment deadline resolves it.
            return Ok(match report.observation {
                Ownership::Live => Directive::Continue,
                Ownership::Exited | Ownership::Stopped => Directive::AwaitAdmission,
            });
        }
        if run.execution.as_deref() != Some(&report.execution_id.to_string()) {
            return Ok(Directive::Stop);
        }
        let active = run.finish.is_none() && run.recovery.is_none();
        let mut directive = if run.recovery.is_some() {
            Directive::Stop
        } else {
            Directive::Continue
        };
        match report.observation {
            Ownership::Live if active => {
                tx.execute(
                    "UPDATE runs SET owner_deadline=?,reconcile_deadline=NULL WHERE id=?",
                    params![now + recovery::GRACE, run.id],
                )?;
            }
            Ownership::Exited | Ownership::Stopped => {
                if active {
                    recovery::interrupt(tx, &run.id, &run.issue)?;
                }
                if matches!(report.observation, Ownership::Stopped) && run.stop_pending {
                    tx.execute("UPDATE runs SET stop_pending=0 WHERE id=?", [&run.id])?;
                    changed(tx, "local_stop_verified", RUNNER_ID, &run.issue, &run.id)?;
                }
                directive = Directive::Stop;
            }
            Ownership::Live => (),
        }
        Ok(directive)
    }

    pub fn runner(&self, bearer: &str) -> Result<()> {
        self.keys
            .runner(bearer)
            .then_some(())
            .ok_or(Error::Unauthorized)
    }

    // Called on a compatible runner connection and again on a scheduling wake-up.
    pub fn assignment(
        &mut self,
        bearer: &str,
        capability: ModelEffort<'_>,
    ) -> Result<Option<Assignment>> {
        self.runner(bearer)?;
        let now = (self.clock)();
        // Commit any due expiry even if this selector finds no eligible work.
        // The exclusive store keeps that decision serialized with this claim.
        self.sweep_at(now)?;
        let tx = self.db.transaction()?;
        let held: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM runs WHERE runner=? AND (stop_pending=1 OR retry_after IS NOT NULL))",[RUNNER_ID], |r|r.get(0))?;
        if held {
            return Ok(None);
        }
        let active = tx
            .query_row(
                "SELECT id,execution_id,launch FROM runs WHERE runner=? AND finish IS NULL AND recovery IS NULL",
                [RUNNER_ID],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        let (id, launch) = match active {
            Some((_, Some(_), _)) => return Ok(None),
            Some((id, None, launch)) => (parse_id(&id)?, serde_json::from_str(&launch)?),
            None => {
                let Ok(repository) = &self.repository else {
                    return Ok(None);
                };
                let issue = tx
                    .query_row(
                        "SELECT id,task,state_entry_version FROM issues
                     WHERE workflow_state=? AND NOT EXISTS (
                         SELECT 1 FROM runs WHERE runs.issue_id=issues.id
                         AND COALESCE(recovery,'')!='launch_timeout'
                     ) ORDER BY number LIMIT 1",
                        [WorkflowStateId::IMPLEMENT.as_str()],
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, i64>(2)?,
                            ))
                        },
                    )
                    .optional()?;
                let Some((issue, task, state_entry_version)) = issue else {
                    return Ok(None);
                };
                // This connection advertises one slot. The active-run read above
                // established that it is free in this claim transaction.
                let snapshot = RunnerCapacity {
                    runner_id: RUNNER_ID,
                    free_slots: 1,
                    capabilities: &[capability],
                };
                let (runner_id, choice) = match routing::select(&[FIXED_CHOICE], &[snapshot]) {
                    Selection::Candidate { runner_id, choice } => (runner_id, choice),
                    Selection::Waiting => return Ok(None),
                    Selection::InvalidPolicy => {
                        return Err(Error::Invalid("invalid fixed routing policy"));
                    }
                };
                let id = Uuid::new_v4();
                let launch = Launch {
                    issue_id: parse_id(&issue)?,
                    task,
                    repository: repository.clone(),
                    workflow_state: WorkflowStateId::IMPLEMENT,
                    state_entry_version,
                    workflow_revision: WORKFLOW_REVISION,
                    guidance: self.guidance.clone(),
                    model: choice.model.into(),
                    effort: choice.effort.into(),
                };
                tx.execute(
                    "INSERT INTO runs(id,issue_id,runner,seed_id,launch,assignment_deadline) VALUES (?,?,?,?,?,?)",
                    params![
                        id.to_string(),
                        issue,
                        runner_id,
                        self.keys.fingerprint(),
                        serde_json::to_string(&launch)?,
                        now+recovery::GRACE,
                    ],
                )?;
                tx.execute(
                    "UPDATE recovery_clock SET observed=max(observed,?) WHERE singleton=1",
                    [now],
                )?;
                changed(&tx, "run_assigned", runner_id, &issue, &id.to_string())?;
                (id, launch)
            }
        };
        tx.commit()?;
        Ok(Some(Assignment {
            run_id: id,
            run_key: self.keys.issue(id),
            model: launch.model,
            effort: launch.effort,
        }))
    }

    fn with_run<T>(
        &mut self,
        id: Uuid,
        bearer: &str,
        operation: impl FnOnce(&Transaction<'_>, &Run, i64) -> Result<T>,
    ) -> Result<T> {
        if !self.keys.valid_run(id, bearer) {
            return Err(Error::Unauthorized);
        }
        let tx = self.db.transaction()?;
        let now = (self.clock)();
        let expired = recovery::expire(&tx, now)?;
        let run = tx.query_row(
            "SELECT id,issue_id,execution_id,launch,finish,receipt,recovery,stop_pending FROM runs WHERE id=? AND seed_id=? AND recovery IS NULL",
            params![id.to_string(), self.keys.fingerprint()], Run::from_row).optional()?;
        // Commit an expired claim even when this is the late request that discovered it.
        let result = match run {
            Some(run) => Ok(operation(&tx, &run, now)?),
            None => Err(Error::Unauthorized),
        };
        tx.commit()?;
        self.dispatch_changed |= expired;
        result
    }

    pub fn start(&mut self, id: Uuid, key: &str, start: Start) -> Result<()> {
        self.with_run(id, key, |tx, run, now| {
            let deadline = now + recovery::GRACE;
            if run.finish.is_some() {
                return Err(Error::Unauthorized);
            }
            let execution = start.execution_id.to_string();
            if let Some(existing) = &run.execution {
                return if existing == &execution {
                    Ok(())
                } else {
                    Err(Error::Conflict("another executor owns this start"))
                };
            }
            tx.execute(
                "UPDATE runs SET execution_id=?,owner_deadline=?,stop_pending=1 WHERE id=?",
                params![execution, deadline, run.id],
            )?;
            changed(tx, "run_started", &run.id, &run.issue, &run.id)
        })
    }

    pub fn launch(&mut self, id: Uuid, key: &str) -> Result<Launch> {
        self.with_run(id, key, |_, run, _| {
            run.running()?;
            Ok(serde_json::from_str(&run.launch)?)
        })
    }

    pub fn log(&mut self, id: Uuid, key: &str, chunk: LogChunk) -> Result<()> {
        self.with_run(id, key, |tx, run, _| {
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

    pub fn finish(&mut self, id: Uuid, key: &str, report: Finish) -> Result<Receipt> {
        self.with_run(id, key, |tx, run, _| {
            let encoded = serde_json::to_string(&report)?;
            if let (Some(finish), Some(receipt)) = (&run.finish, &run.receipt) {
                if &encoded != finish {
                    return Err(Error::Unauthorized);
                }
                return Ok(serde_json::from_str(receipt)?);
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
                    AND issue_id=? AND run_id=?)",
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
            changed(tx, "run_finished", &run.id, &run.issue, &run.id)?;
            Ok(receipt)
        })
    }

    pub fn show(&self, user: &str, id: Uuid) -> Result<Value> {
        if !self.keys.user(user) {
            return Err(Error::Unauthorized);
        }
        let issue = id.to_string();
        let (number, task, version, strikes, state, entry): (u64, String, u64, u32, String, i64) = self
            .db
            .query_row(
                "SELECT number,task,version,strikes,workflow_state,state_entry_version FROM issues WHERE id=?",
                [&issue],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .optional()?
            .ok_or(Error::Missing)?;
        let run = self
            .db
            .query_row(
                "SELECT id,issue_id,execution_id,launch,finish,receipt,recovery,stop_pending FROM runs WHERE issue_id=? ORDER BY rowid DESC LIMIT 1",
                [&issue],
                Run::from_row,
            )
            .optional()?;
        let state = WorkflowStateId::from(state);
        let done = state == WorkflowStateId::DONE;
        let repository_hold = self
            .repository
            .as_ref()
            .err()
            .filter(|_| run.is_none() && !done)
            .cloned();
        let held_run = self.db.query_row(
            "SELECT id FROM runs WHERE runner=? AND stop_pending=1 AND (finish IS NOT NULL OR recovery IS NOT NULL)",
            [RUNNER_ID], |r|r.get::<_,String>(0)).optional()?;
        let retry_after = self.db.query_row(
            "SELECT max(retry_after) FROM runs WHERE runner=?",
            [RUNNER_ID],
            |r| r.get::<_, Option<i64>>(0),
        )?;
        let hold = if run.as_ref().map_or(!done, |attempt| {
            attempt.stop_pending || (!done && attempt.recovery.as_deref() == Some("launch_timeout"))
        }) {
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
        } else if repository_hold.is_some() {
            "repository_unavailable"
        } else {
            "waiting"
        };
        let mut view = Value::Null;
        if let Some(run) = run {
            let mut past = self.db.prepare(
                "SELECT id, recovery, launch FROM runs WHERE issue_id=? AND id!=? ORDER BY rowid",
            )?;
            for row in past.query_map(params![issue, run.id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })? {
                let (id, outcome, launch) = row?;
                previous.push(json!({"id":id,"recovery":outcome,"launch":serde_json::from_str::<Launch>(&launch)?}));
            }
            let mut stmt = self
                .db
                .prepare("SELECT chunk FROM run_logs WHERE run_id=? ORDER BY sequence")?;
            let logs = stmt
                .query_map([&run.id], |r| r.get::<_, String>(0))?
                .map(|s| Ok(serde_json::from_str::<LogChunk>(&s?)?))
                .collect::<Result<Vec<_>>>()?;
            let result = run
                .receipt
                .map(|s| serde_json::from_str::<Receipt>(&s))
                .transpose()?;
            let (phase, issue_status) = if result.is_some() || run.recovery.is_some() {
                ("settled", "idle")
            } else if run.execution.is_some() {
                ("running", "running")
            } else {
                ("assigned", "assigned")
            };
            status = issue_status;
            view = json!({
                "id": run.id,
                "runner": RUNNER_ID,
                "phase": phase,
                "launch": serde_json::from_str::<Launch>(&run.launch)?,
                "logs": logs,
                "result": result,
                "recovery": run.recovery,
                "stop_pending": run.stop_pending,
            });
        }
        Ok(json!({
            "issue_id": id,
            "number": number,
            "task": task,
            "version": version,
            "strikes": strikes,
            "previous_attempts": previous,
            "workflow_state": state,
            "state_entry_version": entry,
            "workflow_revision": WORKFLOW_REVISION,
            "status": status,
            "hold_reason": hold,
            "run": view,
        }))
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

impl Run {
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
mod tests {
    use super::*;

    #[test]
    fn a_fresh_claim_requires_a_selected_capability() -> anyhow::Result<()> {
        let keys = Keys::new(&"ab".repeat(32), "fixture-user", "fixture-runner", None)?;
        let mut store = Store::open(
            Path::new(":memory:"),
            keys,
            Ok(Repository {
                path: "repo".into(),
                revision: "main".into(),
                commit: "fixture".into(),
            }),
            String::new(),
        )?;
        let issue = store.create(
            "fixture-user",
            CreateIssue {
                request_id: Uuid::new_v4(),
                task: "exercise selection".into(),
            },
        )?;
        let unsupported = ModelEffort {
            effort: "unsupported",
            ..FIXED_CHOICE
        };
        assert!(store.assignment("fixture-runner", unsupported)?.is_none());
        assert!(store.show("fixture-user", issue.issue_id)?["run"].is_null());

        let assignment = store
            .assignment("fixture-runner", FIXED_CHOICE)?
            .expect("matching candidate");
        assert_eq!(assignment.model, FIXED_CHOICE.model);
        assert_eq!(assignment.effort, FIXED_CHOICE.effort);
        Ok(())
    }
}

#[cfg(test)]
mod recovery_tests;
