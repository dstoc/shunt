//! Timing and settlement for a single local runner. All deadlines use server time.

use rusqlite::{Transaction, params};

use crate::store::{Error, finished};

pub const GRACE: i64 = 300;
const LAUNCH_BACKOFF: i64 = 300;

pub fn restart(tx: &Transaction<'_>, now: i64) -> Result<(), Error> {
    // An observed renewal begins a new ownership period. Without a renewal,
    // a second restart keeps the first persisted reconciliation deadline.
    tx.execute(
        "UPDATE runs SET reconcile_deadline=? WHERE execution_id IS NOT NULL
        AND finish IS NULL AND recovery IS NULL AND reconcile_deadline IS NULL",
        [now + GRACE],
    )?;
    expire(tx, now)?;
    Ok(())
}

pub fn expire(tx: &Transaction<'_>, now: i64) -> Result<bool, Error> {
    // Anchor elapsed time while a timer matters. A clock correction between
    // boots must not rewind a previously observed reconciliation window.
    tx.execute("UPDATE recovery_clock SET observed=? WHERE singleton=1 AND observed<?
        AND EXISTS(SELECT 1 FROM runs WHERE (finish IS NULL AND recovery IS NULL) OR retry_after IS NOT NULL)",
        params![now, now])?;
    let agent_changes = crate::store::agents::expire(tx, now)?;
    let mut stmt = tx.prepare("SELECT id, issue_id, execution_id IS NOT NULL FROM runs
        WHERE issue_id IS NOT NULL AND finish IS NULL AND recovery IS NULL AND
        CASE WHEN execution_id IS NULL THEN assignment_deadline ELSE COALESCE(reconcile_deadline,owner_deadline) END <= ?")?;
    let due = stmt
        .query_map([now], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, bool>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, issue, started) in &due {
        if *started {
            interrupt(tx, id, issue)?;
        } else {
            tx.execute(
                "UPDATE runs SET recovery='launch_timeout',retry_after=? WHERE id=?",
                params![now + LAUNCH_BACKOFF, id],
            )?;
            finished(tx, "server", issue, id)?;
        }
    }
    let released = tx.execute(
        "UPDATE runs SET retry_after=NULL WHERE retry_after<=?",
        [now],
    )?;
    Ok(agent_changes || !due.is_empty() || released != 0)
}

pub fn interrupt(tx: &Transaction<'_>, id: &str, issue: &str) -> Result<(), Error> {
    tx.execute("UPDATE runs SET recovery='interrupted' WHERE id=?", [id])?;
    finished(tx, "server", issue, id)
}

/// A terminal transition releases only a reservation that has never admitted a start.
/// Existing run-key and runner-slot queries both fence a recovered attempt.
pub fn cancel_before_start(tx: &Transaction<'_>, issue: &str) -> Result<Option<String>, Error> {
    use rusqlite::OptionalExtension;
    Ok(tx
        .query_row(
            "UPDATE runs SET recovery='cancelled_before_start'
         WHERE issue_id=? AND execution_id IS NULL AND finish IS NULL AND recovery IS NULL
         RETURNING id",
            [issue],
            |row| row.get(0),
        )
        .optional()?)
}
