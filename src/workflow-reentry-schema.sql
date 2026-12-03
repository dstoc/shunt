-- Entry versions are unique within an issue.
-- A launch from a previous visit cannot decide whether this visit is ready.
DROP VIEW resumable_issues;
CREATE VIEW resumable_issues AS
    SELECT i.id FROM issues i WHERE COALESCE((
        SELECT r.finish IS NOT NULL AND h.run_id IS NOT NULL
        FROM runs r LEFT JOIN run_handoffs h ON h.run_id=r.id
        WHERE r.issue_id=i.id
          AND json_extract(r.launch,'$.state_entry_version')=i.state_entry_version
          AND COALESCE(r.recovery,'') NOT IN
             ('launch_timeout','blocked_before_start','duplicate_before_start')
        ORDER BY r.rowid DESC LIMIT 1
    ),1);
PRAGMA user_version=17;
