-- Owner cancellation and rearm receipts for one immutable run.
CREATE TABLE pending_cancellations (
    run_id TEXT PRIMARY KEY REFERENCES runs(id),
    cancel_base_version INTEGER NOT NULL CHECK (cancel_base_version > 0),
    resume_base_version INTEGER CHECK (resume_base_version > cancel_base_version)
) STRICT;

DROP VIEW resumable_issues;
CREATE VIEW resumable_issues AS
    SELECT i.id FROM issues i WHERE COALESCE((
        SELECT c.resume_base_version IS NOT NULL OR (r.finish IS NOT NULL AND h.run_id IS NOT NULL)
        FROM runs r LEFT JOIN run_handoffs h ON h.run_id=r.id
        LEFT JOIN pending_cancellations c ON c.run_id=r.id
        WHERE r.issue_id=i.id
          AND json_extract(r.launch,'$.state_entry_version')=i.state_entry_version
          AND COALESCE(r.recovery,'') NOT IN
             ('launch_timeout','blocked_before_start','duplicate_before_start')
        ORDER BY r.rowid DESC LIMIT 1
    ),1);
