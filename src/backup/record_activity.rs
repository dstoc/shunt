use anyhow::{Result, ensure};
use rusqlite::Connection;

pub(super) fn verify_settlements(db: &Connection) -> Result<()> {
    // Recognize the terminal projections from usage-settlement-schema.sql at
    // the stored sequence. Both activity joins use their primary keys.
    let consistent: bool = db.query_row(
        "SELECT NOT EXISTS(
            SELECT 1 FROM runs r
            LEFT JOIN activity a ON a.sequence=r.settlement_sequence
            LEFT JOIN activity_related p ON p.issue_id=r.issue_id AND p.sequence=a.sequence
            WHERE (r.finish IS NOT NULL OR r.recovery IS NOT NULL)
              AND (a.sequence IS NULL OR r.settlement_timestamp IS NOT a.timestamp OR (
                (a.run_id=r.id AND a.issue_id=r.issue_id AND (
                    (a.kind='run_finished' AND (r.finish IS NOT NULL OR r.recovery IN ('launch_timeout','interrupted')))
                    OR (a.kind='run_cancelled_before_start' AND r.recovery='cancelled_before_start')
                    OR (a.kind IN ('run_blocked_before_start','duplicate_changed')
                        AND r.recovery IN ('blocked_before_start','duplicate_before_start'))
                ))
                OR (p.run_id=r.id AND (
                    (a.actor='user' AND r.recovery IN ('blocked_before_start','duplicate_before_start')
                     AND ((a.kind='duplicate_changed' AND p.kind IN ('duplicate_changed','blocker_resolution_changed'))
                          OR (a.kind='issue_created' AND p.kind='blocking_relations_added')))
                    OR (p.kind='blocker_reopened' AND r.recovery='blocked_before_start'
                        AND a.kind='issue_transitioned' AND a.actor='external:tracer' AND a.run_id IS NULL
                        AND a.issue_id<>p.issue_id AND EXISTS (
                            SELECT 1 FROM workflow_edges e JOIN workflow_states s
                              ON (s.revision,s.id)=(e.revision,e.source)
                            WHERE (e.revision,e.source,e.action,e.destination)=
                                  (a.workflow_revision,a.from_state,a.action,a.workflow_state)
                              AND s.kind='terminal' AND e.external))
                ))
              ) IS NOT TRUE)
        )",
        [],
        |row| row.get(0),
    )?;
    ensure!(consistent, "inconsistent run settlement activity");
    Ok(())
}

pub(super) fn verify_comments(db: &Connection) -> Result<()> {
    let consistent: bool = db.query_row(
        "SELECT NOT EXISTS(
            SELECT 1 FROM issue_comments c LEFT JOIN activity a ON a.sequence=c.sequence
            WHERE a.kind IS NOT 'comment_added' OR a.issue_id IS NOT c.issue_id
               OR a.issue_version IS NOT c.issue_version OR a.actor IS NOT 'user' OR a.run_id IS NOT NULL
        )",
        [],
        |row| row.get(0),
    )?;
    ensure!(consistent, "inconsistent comment activity");
    Ok(())
}
