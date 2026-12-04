use super::*;

pub(super) fn record_cancellation(
    tx: &Transaction<'_>,
    actor: &str,
    issue: &str,
    run: &str,
) -> Result<()> {
    event(tx, "run_cancelled_before_start", actor, issue, Some(run))?;
    record_settlement(tx, run, tx.last_insert_rowid())
}
