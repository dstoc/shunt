CREATE TABLE new_runs (
    id TEXT PRIMARY KEY,
    issue_id TEXT NOT NULL REFERENCES issues(id),
    runner TEXT NOT NULL,
    seed_id TEXT NOT NULL,
    launch TEXT NOT NULL,
    execution_id TEXT,
    finish TEXT,
    receipt TEXT,
    assignment_deadline INTEGER NOT NULL,
    owner_deadline INTEGER,
    reconcile_deadline INTEGER,
    recovery TEXT CHECK (recovery IN ('launch_timeout', 'interrupted', 'cancelled_before_start', 'blocked_before_start', 'duplicate_before_start')),
    stop_pending INTEGER NOT NULL DEFAULT 0 CHECK (stop_pending IN (0,1)),
    retry_after INTEGER,
    CHECK ((finish IS NULL) = (receipt IS NULL)),
    CHECK (finish IS NULL OR execution_id IS NOT NULL),
    CHECK (recovery IS NULL OR finish IS NULL),
    CHECK ((execution_id IS NULL) = (owner_deadline IS NULL)),
    CHECK (reconcile_deadline IS NULL OR execution_id IS NOT NULL),
    CHECK (recovery NOT IN ('launch_timeout', 'cancelled_before_start', 'blocked_before_start', 'duplicate_before_start') OR execution_id IS NULL),
    CHECK (recovery != 'interrupted' OR execution_id IS NOT NULL),
    CHECK (retry_after IS NULL OR recovery IS 'launch_timeout'),
    CHECK (stop_pending = 0 OR execution_id IS NOT NULL)
) STRICT;

-- Preserve the order of historical attempts and their immutable launch snapshots.
INSERT INTO new_runs (rowid,id,issue_id,runner,seed_id,launch,execution_id,finish,receipt,
                      assignment_deadline,owner_deadline,reconcile_deadline,recovery,stop_pending,retry_after)
SELECT rowid,id,issue_id,runner,seed_id,launch,execution_id,finish,receipt,
       assignment_deadline,owner_deadline,reconcile_deadline,recovery,stop_pending,retry_after
FROM runs;

DROP TABLE runs;
ALTER TABLE new_runs RENAME TO runs;
CREATE UNIQUE INDEX one_live_issue ON runs(issue_id) WHERE finish IS NULL AND recovery IS NULL;
CREATE UNIQUE INDEX one_runner_slot ON runs(runner)
    WHERE (finish IS NULL AND recovery IS NULL) OR stop_pending=1;
CREATE INDEX issue_attempts ON runs(issue_id);
ALTER TABLE issues ADD COLUMN duplicate_of TEXT REFERENCES issues(id) CHECK (duplicate_of != id);
CREATE INDEX duplicate_targets ON issues(duplicate_of);
ALTER TABLE activity_related ADD COLUMN run_id TEXT REFERENCES runs(id);

CREATE VIEW issue_roots AS
    SELECT origin.id, CASE WHEN origin.duplicate_of IS NULL THEN origin.id ELSE (
        WITH RECURSIVE chain(id) AS (
            SELECT origin.duplicate_of UNION
            SELECT i.duplicate_of FROM issues i JOIN chain ON chain.id=i.id
            WHERE i.duplicate_of IS NOT NULL
        )
        SELECT i.id FROM issues i JOIN chain ON chain.id=i.id WHERE i.duplicate_of IS NULL
    ) END AS canonical FROM issues origin;

DROP VIEW direct_blockers;
CREATE VIEW direct_blockers AS
    SELECT b.dependent,b.prerequisite,root.id AS canonical,root.workflow_state='done' AS complete
    FROM issue_blockers b JOIN issue_roots p ON p.id=b.prerequisite
    JOIN issues root ON root.id=p.canonical;
PRAGMA user_version=6;
