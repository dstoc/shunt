use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use shunt::protocol::*;
use shunt::routing::{self, ModelEffort, RunnerCapacity, Selection};
use uuid::Uuid;

use crate::auth::Keys;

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
        let mut db = Connection::open(path)?;
        db.execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA locking_mode=EXCLUSIVE; PRAGMA synchronous=FULL;",
        )?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Exclusive)?;
        match tx.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))? {
            0 => tx.execute_batch(include_str!("schema.sql"))?,
            1 => (),
            _ => anyhow::bail!("unsupported Shunt schema version"),
        }
        let mismatch: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE finish IS NULL AND seed_id != ?)",
            [keys.fingerprint()],
            |r| r.get(0),
        )?;
        anyhow::ensure!(
            !mismatch,
            "drain active runs before replacing the server seed"
        );
        tx.commit()?;
        Ok(Self {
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
        let tx = self.db.transaction()?;
        let active = tx
            .query_row(
                "SELECT id,execution_id,launch FROM runs WHERE runner=? AND finish IS NULL",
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
                let issue = tx.query_row(
                    "SELECT id,task FROM issues WHERE NOT EXISTS (SELECT 1 FROM runs WHERE runs.issue_id=issues.id) ORDER BY number LIMIT 1", [],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).optional()?;
                let Some((issue, task)) = issue else {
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
                    workflow_state: STATE.into(),
                    workflow_revision: 1,
                    guidance: self.guidance.clone(),
                    model: choice.model.into(),
                    effort: choice.effort.into(),
                };
                tx.execute(
                    "INSERT INTO runs(id,issue_id,runner,seed_id,launch) VALUES (?,?,?,?,?)",
                    params![
                        id.to_string(),
                        issue,
                        runner_id,
                        self.keys.fingerprint(),
                        serde_json::to_string(&launch)?
                    ],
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
        operation: impl FnOnce(&Transaction<'_>, &Run) -> Result<T>,
    ) -> Result<T> {
        let tx = self.db.transaction()?;
        if !self.keys.valid_run(id, bearer) {
            return Err(Error::Unauthorized);
        }
        let run = tx.query_row(
            "SELECT id,issue_id,execution_id,launch,finish,receipt FROM runs WHERE id=? AND seed_id=?",
            params![id.to_string(), self.keys.fingerprint()],
            Run::from_row,
        ).optional()?.ok_or(Error::Unauthorized)?;
        let result = operation(&tx, &run)?;
        tx.commit()?;
        Ok(result)
    }

    pub fn start(&mut self, id: Uuid, key: &str, start: Start) -> Result<()> {
        self.with_run(id, key, |tx, run| {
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
                "UPDATE runs SET execution_id=? WHERE id=?",
                params![execution, run.id],
            )?;
            changed(tx, "run_started", &run.id, &run.issue, &run.id)
        })
    }

    pub fn launch(&mut self, id: Uuid, key: &str) -> Result<Launch> {
        self.with_run(id, key, |_, run| {
            run.running()?;
            Ok(serde_json::from_str(&run.launch)?)
        })
    }

    pub fn log(&mut self, id: Uuid, key: &str, chunk: LogChunk) -> Result<()> {
        self.with_run(id, key, |tx, run| {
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
        self.with_run(id, key, |tx, run| {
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
            let outcome = match report.process {
                ProcessResult::LaunchFailed { .. } => "launch_failed",
                _ => "stalled", // The one-shot workflow has no transition or blocker handoff.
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
            changed(tx, "run_finished", &run.id, &run.issue, &run.id)?;
            Ok(receipt)
        })
    }

    pub fn show(&self, user: &str, id: Uuid) -> Result<Value> {
        if !self.keys.user(user) {
            return Err(Error::Unauthorized);
        }
        let issue = id.to_string();
        let (number, task, version): (u64, String, u64) = self
            .db
            .query_row(
                "SELECT number,task,version FROM issues WHERE id=?",
                [&issue],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?
            .ok_or(Error::Missing)?;
        let run = self
            .db
            .query_row(
                "SELECT id,issue_id,execution_id,launch,finish,receipt FROM runs WHERE issue_id=?",
                [&issue],
                Run::from_row,
            )
            .optional()?;
        let hold = self.repository.as_ref().err().filter(|_| run.is_none());
        let mut status = String::from(if hold.is_some() {
            "repository_unavailable"
        } else {
            "waiting"
        });
        let mut view = Value::Null;
        if let Some(run) = run {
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
            let phase = if result.is_some() {
                "settled"
            } else if run.execution.is_some() {
                "running"
            } else {
                "assigned"
            };
            status = result
                .as_ref()
                .map(|r| r.outcome.as_str())
                .unwrap_or(phase)
                .to_owned();
            view = json!({
                "id": run.id,
                "runner": RUNNER_ID,
                "phase": phase,
                "launch": serde_json::from_str::<Launch>(&run.launch)?,
                "logs": logs,
                "result": result,
            });
        }
        Ok(json!({
            "issue_id": id,
            "number": number,
            "task": task,
            "version": version,
            "workflow_state": STATE,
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

fn changed(tx: &Transaction<'_>, kind: &str, actor: &str, issue: &str, run: &str) -> Result<()> {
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
        "INSERT INTO activity(kind,actor,issue_id,run_id,workflow_state) VALUES (?,?,?,?,?)",
        params![kind, actor, issue, run, STATE],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_claim_requires_a_selected_capability() -> anyhow::Result<()> {
        let keys = Keys::new(&"ab".repeat(32), "fixture-user", "fixture-runner")?;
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
