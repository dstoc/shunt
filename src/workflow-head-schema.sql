-- Legacy revisions were installed independently. Each becomes its own workflow.
CREATE TABLE workflow_heads (
    id TEXT PRIMARY KEY,
    revision INTEGER NOT NULL UNIQUE,
    FOREIGN KEY(id,revision) REFERENCES workflow_definitions(workflow_id,revision)
        DEFERRABLE INITIALLY DEFERRED
) STRICT;
INSERT INTO workflow_heads
    SELECT CASE revision WHEN 2 THEN 'default' ELSE 'workflow-' || revision END,revision
    FROM workflow_definitions;

CREATE TABLE owned_workflow_definitions (
    revision INTEGER PRIMARY KEY,
    initial TEXT NOT NULL,
    workflow_id TEXT NOT NULL REFERENCES workflow_heads(id),
    UNIQUE(workflow_id,revision),
    FOREIGN KEY(revision,initial) REFERENCES workflow_states(revision,id)
) STRICT;
INSERT INTO owned_workflow_definitions
    SELECT d.revision,d.initial,h.id FROM workflow_definitions d
    JOIN workflow_heads h ON h.revision=d.revision;
DROP TABLE workflow_definitions;
ALTER TABLE owned_workflow_definitions RENAME TO workflow_definitions;

DROP TRIGGER capture_activity_definition;
DROP TRIGGER capture_related_definition;
DROP VIEW direct_blockers;
DROP VIEW issue_roots;
DROP VIEW resumable_issues;

CREATE TABLE workflow_issues (
    number INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    request_id TEXT UNIQUE,
    task TEXT NOT NULL,
    version INTEGER NOT NULL DEFAULT 1,
    strikes INTEGER NOT NULL DEFAULT 0,
    workflow_state TEXT DEFAULT 'implement',
    state_entry_version INTEGER DEFAULT 1 CHECK(state_entry_version BETWEEN 1 AND version),
    initial_links TEXT NOT NULL DEFAULT '[[],[]]',
    duplicate_of TEXT REFERENCES issues(id) CHECK(duplicate_of != id),
    workflow_id TEXT NOT NULL DEFAULT 'default' REFERENCES workflow_heads(id),
    CHECK((workflow_state IS NULL) = (state_entry_version IS NULL))
) STRICT;
INSERT INTO workflow_issues
    SELECT i.number,i.id,i.request_id,i.task,i.version,i.strikes,i.workflow_state,
           i.state_entry_version,i.initial_links,i.duplicate_of,d.workflow_id
    FROM issues i JOIN workflow_definitions d ON d.revision=i.workflow_revision;
DROP TABLE issues;
ALTER TABLE workflow_issues RENAME TO issues;
CREATE INDEX duplicate_targets ON issues(duplicate_of);
CREATE INDEX actor_activity_issues ON issues(workflow_id,workflow_state,id);

CREATE VIEW current_workflow_states AS
    SELECT h.id AS workflow_id,s.revision,s.id,s.kind
    FROM workflow_heads h JOIN workflow_states s ON s.revision=h.revision;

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
    LEFT JOIN current_workflow_states s ON (s.workflow_id,s.id)=(root.workflow_id,root.workflow_state);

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

CREATE TABLE workflow_prompt_versions (
    sequence INTEGER PRIMARY KEY,
    item TEXT NOT NULL, revision INTEGER NOT NULL CHECK(revision > 0),
    workflow_id TEXT REFERENCES workflow_heads(id), state TEXT, name TEXT NOT NULL, body TEXT,
    CHECK((workflow_id IS NULL) = (state IS NULL)),
    UNIQUE(item,revision)
) STRICT;
INSERT INTO workflow_prompt_versions
    SELECT p.sequence,p.item,p.revision,d.workflow_id,p.state,p.name,p.body
    FROM prompt_versions p LEFT JOIN workflow_definitions d ON d.revision=p.workflow_revision;
DROP TABLE prompt_versions;
ALTER TABLE workflow_prompt_versions RENAME TO prompt_versions;

CREATE TABLE workflow_journal_entries (
    workflow_id TEXT NOT NULL REFERENCES workflow_heads(id), state TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK(revision > 0),
    run_id TEXT NOT NULL REFERENCES runs(id), request_id TEXT NOT NULL, body TEXT NOT NULL,
    PRIMARY KEY(workflow_id,state,revision), UNIQUE(run_id,request_id)
) STRICT;
INSERT INTO workflow_journal_entries
    SELECT d.workflow_id,j.state,j.revision,j.run_id,j.request_id,j.body
    FROM journal_entries j JOIN workflow_definitions d ON d.revision=j.workflow_revision;
DROP TABLE journal_entries;
ALTER TABLE workflow_journal_entries RENAME TO journal_entries;

CREATE TRIGGER capture_activity_definition
AFTER INSERT ON activity
BEGIN
    UPDATE activity SET definition_revision=
        (SELECT h.revision FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id WHERE i.id=NEW.issue_id)
    WHERE sequence=NEW.sequence;
END;

CREATE TRIGGER capture_related_definition
AFTER INSERT ON activity_related
BEGIN
    UPDATE activity_related SET definition_revision=
        (SELECT h.revision FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id WHERE i.id=NEW.issue_id)
    WHERE issue_id=NEW.issue_id AND sequence=NEW.sequence;
END;
