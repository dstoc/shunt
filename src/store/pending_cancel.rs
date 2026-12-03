use super::*;
use crate::pending_attempt::{AttemptVersion, PendingAction};

struct Attempt {
    run: Run,
    deadline: i64,
    latest: bool,
    work: bool,
    version: i64,
    cancel_version: Option<i64>,
    resume_version: Option<i64>,
}

impl Store {
    pub(crate) fn change_pending_attempt(
        &mut self,
        key: &str,
        issue: Uuid,
        run: Uuid,
        action: PendingAction,
        body: Result<AttemptVersion>,
    ) -> Result<()> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        let base = body?.base_version;
        if base < 1 {
            return Err(Error::Invalid("expected a positive issue version"));
        }
        let tx = self.db.transaction()?;
        let issue = issue.to_string();
        let run = run.to_string();
        let a = tx.query_row(
            "SELECT r.id,r.issue_id,r.execution_id,r.launch,r.finish,r.receipt,r.recovery,r.stop_pending,
                    r.assignment_deadline,r.id=(SELECT id FROM runs WHERE issue_id=i.id ORDER BY rowid DESC LIMIT 1),
                    s.kind IS 'work',i.version,c.cancel_base_version,c.resume_base_version
             FROM runs r JOIN issues i ON i.id=r.issue_id
             LEFT JOIN current_workflow_states s ON (s.workflow_id,s.id)=(i.workflow_id,i.workflow_state)
             LEFT JOIN pending_cancellations c ON c.run_id=r.id
             WHERE r.id=? AND r.issue_id=?",
            params![run, issue],
            |row| Ok(Attempt {
                run: Run::from_row(row)?,
                deadline: row.get(8)?,
                latest: row.get(9)?,
                work: row.get(10)?,
                version: row.get(11)?,
                cancel_version: row.get(12)?,
                resume_version: row.get(13)?,
            }),
        ).optional()?.ok_or(Error::Missing)?;
        let recorded = match action {
            PendingAction::Cancel => a.cancel_version,
            PendingAction::Resume => a.resume_version,
        };
        if let Some(recorded) = recorded {
            return if recorded == base {
                Ok(())
            } else {
                Err(Error::Conflict(
                    "operation already recorded for another base version",
                ))
            };
        }
        restore::allow_work(&tx)?;
        if !a.latest {
            return Err(Error::Conflict("attempt is no longer current"));
        }
        if a.run.execution.is_some() || a.run.stop_pending {
            return Err(Error::Conflict("attempt has already been admitted"));
        }
        if a.version != base {
            return Err(Error::Conflict("stale issue version"));
        }
        if !a.work {
            return Err(Error::Conflict("issue is outside a work state"));
        }
        a.run.current_entry(&tx)?;
        match action {
            PendingAction::Cancel => {
                if a.deadline <= (self.clock)() {
                    return Err(Error::Conflict("assignment deadline has passed"));
                }
                if recovery::cancel_before_start(&tx, &issue)?.as_deref() != Some(&run) {
                    return Err(Error::Conflict("attempt is no longer assigned"));
                }
                tx.execute(
                    "INSERT INTO pending_cancellations(run_id,cancel_base_version) VALUES(?,?)",
                    params![run, base],
                )?;
                tx.execute("UPDATE issues SET version=version+1 WHERE id=?", [&issue])?;
                record_cancellation(&tx, "user", &issue, &run)?;
            }
            PendingAction::Resume => {
                if a.cancel_version.is_none() {
                    return Err(Error::Conflict("attempt was not canceled by the owner"));
                }
                tx.execute(
                    "UPDATE pending_cancellations SET resume_base_version=? WHERE run_id=?",
                    params![base, run],
                )?;
                changed(&tx, "issue_resumed", "user", &issue, &run)?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}

pub(super) fn parked(db: &Connection, run: &Run) -> Result<bool> {
    if run.recovery.as_deref() != Some("cancelled_before_start") {
        return Ok(false);
    }
    let parked: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pending_cancellations WHERE run_id=? AND resume_base_version IS NULL)",
        [&run.id],
        |row| row.get(0),
    )?;
    Ok(parked && run.launch_in_current_entry(db)?.is_some())
}

pub(super) fn record_cancellation(
    tx: &Transaction<'_>,
    actor: &str,
    issue: &str,
    run: &str,
) -> Result<()> {
    event(tx, "run_cancelled_before_start", actor, issue, Some(run))?;
    record_settlement(tx, run, tx.last_insert_rowid())
}
