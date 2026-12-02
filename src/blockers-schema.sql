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
    recovery TEXT CHECK (recovery IN ('launch_timeout', 'interrupted', 'cancelled_before_start', 'blocked_before_start')),
    stop_pending INTEGER NOT NULL DEFAULT 0 CHECK (stop_pending IN (0,1)),
    retry_after INTEGER,
    CHECK ((finish IS NULL) = (receipt IS NULL)),
    CHECK (finish IS NULL OR execution_id IS NOT NULL),
    CHECK (recovery IS NULL OR finish IS NULL),
    CHECK ((execution_id IS NULL) = (owner_deadline IS NULL)),
    CHECK (reconcile_deadline IS NULL OR execution_id IS NOT NULL),
    CHECK (recovery NOT IN ('launch_timeout', 'cancelled_before_start', 'blocked_before_start') OR execution_id IS NULL),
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
ALTER TABLE issues ADD COLUMN initial_links TEXT NOT NULL DEFAULT '[[],[]]';

CREATE TABLE issue_blockers (
    dependent TEXT NOT NULL REFERENCES issues(id),
    prerequisite TEXT NOT NULL REFERENCES issues(id),
    PRIMARY KEY (dependent, prerequisite),
    CHECK (dependent != prerequisite)
) STRICT;
CREATE INDEX issue_dependents ON issue_blockers(prerequisite, dependent);

-- Additional issue projections share the primary activity row's committed sequence.
CREATE TABLE activity_related (
    sequence INTEGER NOT NULL REFERENCES activity(sequence),
    issue_id TEXT NOT NULL REFERENCES issues(id),
    kind TEXT NOT NULL,
    workflow_state TEXT NOT NULL,
    issue_version INTEGER NOT NULL,
    PRIMARY KEY(issue_id, sequence)
) STRICT;

CREATE VIEW direct_blockers AS
    SELECT b.dependent, b.prerequisite, i.workflow_state='done' AS complete
    FROM issue_blockers b JOIN issues i ON i.id=b.prerequisite;
PRAGMA user_version=5;
