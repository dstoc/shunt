-- Expand pinned schema-14 definitions once. Keep issue, run and activity identities.
CREATE TABLE workflow_definitions (
    revision INTEGER PRIMARY KEY,
    initial TEXT NOT NULL,
    FOREIGN KEY(revision,initial) REFERENCES workflow_states(revision,id)
) STRICT;
INSERT INTO workflow_definitions
    SELECT revision,id FROM workflow_states WHERE (revision=2 AND kind='work')
    OR (revision>2 AND kind='external_wait');

CREATE TABLE workflow_edges (
    revision INTEGER NOT NULL REFERENCES workflow_definitions(revision),
    source TEXT NOT NULL,
    action TEXT NOT NULL CHECK(length(action) BETWEEN 1 AND 64 AND action NOT GLOB '*[^a-z0-9_-]*'),
    destination TEXT NOT NULL,
    run INTEGER NOT NULL CHECK(run IN (0,1)),
    external INTEGER NOT NULL CHECK(external IN (0,1)),
    evidence_kind TEXT CHECK(evidence_kind IN ('file','folder')),
    evidence_name TEXT,
    CHECK(run OR external),
    CHECK((evidence_kind IS NULL) = (evidence_name IS NULL)),
    PRIMARY KEY(revision,source,action),
    FOREIGN KEY(revision,source) REFERENCES workflow_states(revision,id),
    FOREIGN KEY(revision,destination) REFERENCES workflow_states(revision,id)
) STRICT;

INSERT INTO workflow_edges
    SELECT s.revision,s.id,'activate',d.id,0,1,q.kind,q.name
    FROM workflow_states s JOIN workflow_states d ON s.revision=d.revision AND d.kind='work'
    LEFT JOIN action_requirements q ON (q.revision,q.source,q.action)=(s.revision,s.id,'activate')
    WHERE s.kind='external_wait';
INSERT INTO workflow_edges
    SELECT s.revision,s.id,'complete',d.id,1,s.revision=2,NULL,NULL
    FROM workflow_states s JOIN workflow_states d ON s.revision=d.revision AND d.kind='terminal'
    WHERE s.kind='work';
DROP TABLE action_requirements;

-- Multiple ordinary waits can precede or follow the one supported work state.
DROP VIEW direct_blockers;
CREATE TABLE expanded_workflow_states (
    revision INTEGER NOT NULL CHECK (revision BETWEEN 2 AND 4294967295),
    id TEXT NOT NULL CHECK (length(id) BETWEEN 1 AND 64 AND id NOT GLOB '*[^a-z0-9_-]*'),
    kind TEXT NOT NULL CHECK (kind IN ('external_wait','work','terminal')),
    PRIMARY KEY(revision,id)
) STRICT;
INSERT INTO expanded_workflow_states SELECT * FROM workflow_states;
DROP TABLE workflow_states;
ALTER TABLE expanded_workflow_states RENAME TO workflow_states;

CREATE VIEW direct_blockers AS
    SELECT b.dependent,b.prerequisite,root.id AS canonical,s.kind IS 'terminal' AS complete,
        EXISTS(WITH RECURSIVE chain(id) AS (
            SELECT b.prerequisite UNION ALL
            SELECT i.duplicate_of FROM chain JOIN issues i ON i.id=chain.id WHERE i.duplicate_of IS NOT NULL
        ) SELECT 1 FROM chain JOIN proposals q ON q.child=chain.id WHERE q.decision='rejected') AS withdrawn
    FROM issue_blockers b JOIN issue_roots p ON p.id=b.prerequisite JOIN issues root ON root.id=p.canonical
    LEFT JOIN workflow_states s ON (s.revision,s.id)=(root.workflow_revision,root.workflow_state);
PRAGMA user_version=15;
