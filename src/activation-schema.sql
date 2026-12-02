CREATE TABLE workflow_states (
    revision INTEGER NOT NULL CHECK (revision BETWEEN 2 AND 4294967295),
    id TEXT NOT NULL CHECK (length(id) BETWEEN 1 AND 64 AND id NOT GLOB '*[^a-z0-9_-]*'),
    kind TEXT NOT NULL CHECK (kind IN ('external_wait','work','terminal')),
    PRIMARY KEY(revision,id),
    UNIQUE(revision,kind)
) STRICT;
INSERT INTO workflow_states VALUES(2,'implement','work'),(2,'done','terminal');

DROP VIEW resumable_issues;
DROP VIEW direct_blockers;
DROP VIEW issue_roots;
CREATE TABLE revised_issues (
    number INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    request_id TEXT UNIQUE,
    task TEXT NOT NULL,
    version INTEGER NOT NULL DEFAULT 1,
    strikes INTEGER NOT NULL DEFAULT 0,
    workflow_state TEXT DEFAULT 'implement',
    state_entry_version INTEGER DEFAULT 1 CHECK (state_entry_version BETWEEN 1 AND version),
    initial_links TEXT NOT NULL DEFAULT '[[],[]]',
    duplicate_of TEXT REFERENCES issues(id) CHECK (duplicate_of != id),
    workflow_revision INTEGER NOT NULL DEFAULT 2,
    CHECK ((workflow_state IS NULL) = (state_entry_version IS NULL)),
    FOREIGN KEY (workflow_revision,workflow_state) REFERENCES workflow_states(revision,id)
) STRICT;
INSERT INTO revised_issues(number,id,request_id,task,version,strikes,workflow_state,state_entry_version,initial_links,duplicate_of)
    SELECT number,id,request_id,task,version,strikes,workflow_state,state_entry_version,initial_links,duplicate_of FROM issues;
DROP TABLE issues;
ALTER TABLE revised_issues RENAME TO issues;
CREATE INDEX duplicate_targets ON issues(duplicate_of);
CREATE VIEW issue_roots AS
    SELECT origin.id, CASE WHEN origin.duplicate_of IS NULL THEN origin.id ELSE (
        WITH RECURSIVE chain(id) AS (
            SELECT origin.duplicate_of UNION ALL
            SELECT i.duplicate_of FROM issues i JOIN chain ON chain.id=i.id WHERE i.duplicate_of IS NOT NULL
        ) SELECT i.id FROM issues i JOIN chain ON chain.id=i.id WHERE i.duplicate_of IS NULL
    ) END AS canonical FROM issues origin;
CREATE VIEW direct_blockers AS
    SELECT b.dependent,b.prerequisite,root.id AS canonical,s.kind IS 'terminal' AS complete,
        EXISTS(WITH RECURSIVE chain(id) AS (
            SELECT b.prerequisite UNION ALL
            SELECT i.duplicate_of FROM chain JOIN issues i ON i.id=chain.id WHERE i.duplicate_of IS NOT NULL
        ) SELECT 1 FROM chain JOIN proposals q ON q.child=chain.id WHERE q.decision='rejected') AS withdrawn
    FROM issue_blockers b JOIN issue_roots p ON p.id=b.prerequisite JOIN issues root ON root.id=p.canonical
    LEFT JOIN workflow_states s ON (s.revision,s.id)=(root.workflow_revision,root.workflow_state);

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
PRAGMA user_version=9;
