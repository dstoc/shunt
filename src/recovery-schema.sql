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
    recovery TEXT CHECK (recovery IN ('launch_timeout', 'interrupted')),
    stop_pending INTEGER NOT NULL DEFAULT 0 CHECK (stop_pending IN (0,1)),
    retry_after INTEGER,
    CHECK ((finish IS NULL) = (receipt IS NULL)),
    CHECK (finish IS NULL OR execution_id IS NOT NULL),
    CHECK (recovery IS NULL OR finish IS NULL),
    CHECK ((execution_id IS NULL) = (owner_deadline IS NULL)),
    CHECK (reconcile_deadline IS NULL OR execution_id IS NOT NULL),
    CHECK (recovery != 'launch_timeout' OR execution_id IS NULL),
    CHECK (recovery != 'interrupted' OR execution_id IS NOT NULL),
    CHECK (retry_after IS NULL OR recovery IS 'launch_timeout'),
    CHECK (stop_pending = 0 OR execution_id IS NOT NULL)
) STRICT;

INSERT INTO new_runs(id,issue_id,runner,seed_id,launch,execution_id,finish,receipt,
                     assignment_deadline,owner_deadline,stop_pending)
SELECT r.id,r.issue_id,r.runner,r.seed_id,r.launch,r.execution_id,r.finish,r.receipt,
       COALESCE((SELECT min(timestamp) FROM activity WHERE run_id=r.id AND kind='run_assigned'),0)+300,
       CASE WHEN r.execution_id IS NOT NULL THEN
          COALESCE((SELECT min(timestamp) FROM activity WHERE run_id=r.id AND kind='run_started'),0)+300 END,
       r.execution_id IS NOT NULL AND r.finish IS NULL
FROM runs r ORDER BY r.rowid;

DROP TABLE runs;
ALTER TABLE new_runs RENAME TO runs;
CREATE UNIQUE INDEX one_live_issue ON runs(issue_id) WHERE finish IS NULL AND recovery IS NULL;
CREATE UNIQUE INDEX one_runner_slot ON runs(runner)
    WHERE (finish IS NULL AND recovery IS NULL) OR stop_pending=1;
CREATE INDEX issue_attempts ON runs(issue_id);
ALTER TABLE issues ADD COLUMN strikes INTEGER NOT NULL DEFAULT 0;
UPDATE issues SET strikes=(SELECT count(*) FROM runs WHERE issue_id=issues.id AND json_extract(receipt,'$.outcome')='stalled');
CREATE TABLE recovery_clock (
    singleton INTEGER PRIMARY KEY CHECK (singleton=1),
    observed INTEGER NOT NULL
) STRICT;
INSERT INTO recovery_clock VALUES(1,0);
PRAGMA user_version=2;
