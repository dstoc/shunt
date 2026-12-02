-- A proposed issue has no workflow entry until its supervisor approves it.
DROP VIEW direct_blockers;
DROP VIEW issue_roots;
CREATE TABLE new_issues (
    number INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    request_id TEXT UNIQUE,
    task TEXT NOT NULL,
    version INTEGER NOT NULL DEFAULT 1,
    strikes INTEGER NOT NULL DEFAULT 0,
    workflow_state TEXT DEFAULT 'implement' CHECK (workflow_state IN ('implement','done')),
    state_entry_version INTEGER DEFAULT 1 CHECK (state_entry_version BETWEEN 1 AND version),
    initial_links TEXT NOT NULL DEFAULT '[[],[]]',
    duplicate_of TEXT REFERENCES issues(id) CHECK (duplicate_of != id),
    CHECK ((workflow_state IS NULL) = (state_entry_version IS NULL))
) STRICT;
INSERT INTO new_issues (number,id,request_id,task,version,strikes,workflow_state,state_entry_version,initial_links,duplicate_of)
SELECT number,id,request_id,task,version,strikes,workflow_state,state_entry_version,initial_links,duplicate_of FROM issues;
DROP TABLE issues;
ALTER TABLE new_issues RENAME TO issues;
CREATE INDEX duplicate_targets ON issues(duplicate_of);

CREATE TABLE new_activity (
    sequence INTEGER PRIMARY KEY, timestamp INTEGER NOT NULL DEFAULT (unixepoch()),
    kind TEXT NOT NULL, actor TEXT NOT NULL, issue_id TEXT NOT NULL REFERENCES issues(id),
    run_id TEXT REFERENCES runs(id), workflow_state TEXT, issue_version INTEGER, action TEXT,
    from_state TEXT, from_entry_version INTEGER, workflow_revision INTEGER
) STRICT;
INSERT INTO new_activity SELECT sequence,timestamp,kind,actor,issue_id,run_id,workflow_state,
    issue_version,action,from_state,from_entry_version,workflow_revision FROM activity;
DROP TABLE activity;
ALTER TABLE new_activity RENAME TO activity;
CREATE INDEX transition_by_run ON activity(issue_id,run_id) WHERE kind='issue_transitioned';

CREATE TABLE new_related (
    sequence INTEGER NOT NULL REFERENCES activity(sequence), issue_id TEXT NOT NULL REFERENCES issues(id),
    kind TEXT NOT NULL, workflow_state TEXT, issue_version INTEGER NOT NULL, run_id TEXT REFERENCES runs(id),
    PRIMARY KEY(issue_id,sequence)
) STRICT;
INSERT INTO new_related SELECT sequence,issue_id,kind,workflow_state,issue_version,run_id FROM activity_related;
DROP TABLE activity_related;
ALTER TABLE new_related RENAME TO activity_related;

CREATE TABLE proposals (
    child TEXT PRIMARY KEY REFERENCES issues(id), creator_run TEXT NOT NULL REFERENCES runs(id),
    request_id TEXT NOT NULL, initial_task TEXT NOT NULL, requested_state TEXT NOT NULL CHECK(requested_state IN ('implement','done')),
    blocks_parent INTEGER NOT NULL CHECK(blocks_parent IN (0,1)),
    decision TEXT CHECK(decision IN ('approved','rejected')), reviewer TEXT,
    CHECK ((decision IS NULL) = (reviewer IS NULL)), UNIQUE(creator_run,request_id)
) STRICT;
CREATE TABLE run_handoffs (
    run_id TEXT PRIMARY KEY REFERENCES runs(id), base_version INTEGER NOT NULL, blockers TEXT NOT NULL
) STRICT;

CREATE VIEW issue_roots AS
    SELECT origin.id, CASE WHEN origin.duplicate_of IS NULL THEN origin.id ELSE (
        WITH RECURSIVE chain(id) AS (
            SELECT origin.duplicate_of UNION ALL
            SELECT i.duplicate_of FROM issues i JOIN chain ON chain.id=i.id WHERE i.duplicate_of IS NOT NULL
        ) SELECT i.id FROM issues i JOIN chain ON chain.id=i.id WHERE i.duplicate_of IS NULL
    ) END AS canonical FROM issues origin;
CREATE VIEW direct_blockers AS
    SELECT b.dependent,b.prerequisite,root.id AS canonical,root.workflow_state IS 'done' AS complete,
        EXISTS(WITH RECURSIVE chain(id) AS (
            SELECT b.prerequisite UNION ALL
            SELECT i.duplicate_of FROM chain JOIN issues i ON i.id=chain.id WHERE i.duplicate_of IS NOT NULL
        ) SELECT 1 FROM chain JOIN proposals q ON q.child=chain.id WHERE q.decision='rejected') AS withdrawn
    FROM issue_blockers b JOIN issue_roots p ON p.id=b.prerequisite JOIN issues root ON root.id=p.canonical;

-- Only the latest disposition that consumed an attempt controls ordinary eligibility.
-- A subsequent unstarted timeout or relation fence retains the original retry rules.
CREATE VIEW resumable_issues AS
    SELECT i.id FROM issues i WHERE COALESCE((
        SELECT r.finish IS NOT NULL AND h.run_id IS NOT NULL
        FROM runs r LEFT JOIN run_handoffs h ON h.run_id=r.id
        WHERE r.issue_id=i.id AND COALESCE(r.recovery,'') NOT IN
            ('launch_timeout','blocked_before_start','duplicate_before_start')
        ORDER BY r.rowid DESC LIMIT 1
    ),1);
PRAGMA user_version=7;
