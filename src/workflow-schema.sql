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
    recovery TEXT CHECK (recovery IN ('launch_timeout', 'interrupted', 'cancelled_before_start')),
    stop_pending INTEGER NOT NULL DEFAULT 0 CHECK (stop_pending IN (0,1)),
    retry_after INTEGER,
    CHECK ((finish IS NULL) = (receipt IS NULL)),
    CHECK (finish IS NULL OR execution_id IS NOT NULL),
    CHECK (recovery IS NULL OR finish IS NULL),
    CHECK ((execution_id IS NULL) = (owner_deadline IS NULL)),
    CHECK (reconcile_deadline IS NULL OR execution_id IS NOT NULL),
    CHECK (recovery NOT IN ('launch_timeout', 'cancelled_before_start') OR execution_id IS NULL),
    CHECK (recovery != 'interrupted' OR execution_id IS NOT NULL),
    CHECK (retry_after IS NULL OR recovery IS 'launch_timeout'),
    CHECK (stop_pending = 0 OR execution_id IS NOT NULL)
) STRICT;

-- v2 captures every launch in the initial implement entry. Keep the original workflow revision.
INSERT INTO new_runs (rowid,id,issue_id,runner,seed_id,launch,execution_id,finish,receipt,
                      assignment_deadline,owner_deadline,reconcile_deadline,recovery,stop_pending,retry_after)
SELECT rowid,id,issue_id,runner,seed_id,json_insert(launch,'$.state_entry_version',1),
       execution_id,finish,receipt,assignment_deadline,owner_deadline,reconcile_deadline,recovery,stop_pending,retry_after
FROM runs;

DROP TABLE runs;
ALTER TABLE new_runs RENAME TO runs;
CREATE UNIQUE INDEX one_live_issue ON runs(issue_id) WHERE finish IS NULL AND recovery IS NULL;
CREATE UNIQUE INDEX one_runner_slot ON runs(runner)
    WHERE (finish IS NULL AND recovery IS NULL) OR stop_pending=1;
CREATE INDEX issue_attempts ON runs(issue_id);
ALTER TABLE issues ADD COLUMN workflow_state TEXT NOT NULL DEFAULT 'implement'
    CHECK (workflow_state IN ('implement','done'));
ALTER TABLE issues ADD COLUMN state_entry_version INTEGER NOT NULL DEFAULT 1
    CHECK (state_entry_version BETWEEN 1 AND version);

-- The transition activity row is also the committed progress evidence.
ALTER TABLE activity ADD COLUMN issue_version INTEGER;
ALTER TABLE activity ADD COLUMN action TEXT;
ALTER TABLE activity ADD COLUMN from_state TEXT;
ALTER TABLE activity ADD COLUMN from_entry_version INTEGER;
ALTER TABLE activity ADD COLUMN workflow_revision INTEGER;
CREATE INDEX transition_by_run ON activity(issue_id,run_id) WHERE kind='issue_transitioned';
PRAGMA user_version=3;
