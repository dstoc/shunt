DROP VIEW direct_blockers;
DROP VIEW resumable_issues;
CREATE TABLE reviewed_workflow_states (
    revision INTEGER NOT NULL CHECK (revision BETWEEN 2 AND 4294967295),
    id TEXT NOT NULL CHECK (length(id) BETWEEN 1 AND 64 AND id NOT GLOB '*[^a-z0-9_-]*'),
    kind TEXT NOT NULL CHECK (kind IN ('external_wait','work','terminal','review')),
    PRIMARY KEY(revision,id),
    UNIQUE(revision,kind)
) STRICT;
INSERT INTO reviewed_workflow_states SELECT * FROM workflow_states;
DROP TABLE workflow_states;
ALTER TABLE reviewed_workflow_states RENAME TO workflow_states;
CREATE VIEW direct_blockers AS
    SELECT b.dependent,b.prerequisite,root.id AS canonical,s.kind IS 'terminal' AS complete,
        EXISTS(WITH RECURSIVE chain(id) AS (
            SELECT b.prerequisite UNION ALL
            SELECT i.duplicate_of FROM chain JOIN issues i ON i.id=chain.id WHERE i.duplicate_of IS NOT NULL
        ) SELECT 1 FROM chain JOIN proposals q ON q.child=chain.id WHERE q.decision='rejected') AS withdrawn
    FROM issue_blockers b JOIN issue_roots p ON p.id=b.prerequisite JOIN issues root ON root.id=p.canonical
    LEFT JOIN workflow_states s ON (s.revision,s.id)=(root.workflow_revision,root.workflow_state);

-- Review work revisits get their own attempt eligibility. Capacity remains global.
CREATE VIEW resumable_issues AS
    SELECT i.id FROM issues i WHERE COALESCE((
        SELECT r.finish IS NOT NULL AND h.run_id IS NOT NULL
        FROM runs r LEFT JOIN run_handoffs h ON h.run_id=r.id
        WHERE r.issue_id=i.id AND COALESCE(r.recovery,'') NOT IN
            ('launch_timeout','blocked_before_start','duplicate_before_start')
          AND (NOT EXISTS(SELECT 1 FROM workflow_states s
                   WHERE s.revision=i.workflow_revision AND s.kind='review')
               OR (json_extract(r.launch,'$.workflow_revision')=i.workflow_revision
                   AND json_extract(r.launch,'$.workflow_state')=i.workflow_state
                   AND json_extract(r.launch,'$.state_entry_version')=i.state_entry_version))
        ORDER BY r.rowid DESC LIMIT 1
    ),1);
CREATE TABLE review_requirements (
    revision INTEGER PRIMARY KEY,
    state TEXT NOT NULL,
    name TEXT NOT NULL CHECK(length(name) BETWEEN 1 AND 128),
    kind TEXT NOT NULL CHECK(kind IN ('file','folder')),
    UNIQUE(revision,kind),
    FOREIGN KEY(revision,state) REFERENCES workflow_states(revision,id)
) STRICT;

CREATE UNIQUE INDEX artifact_versions_by_issue ON artifact_versions(issue,id);

CREATE UNIQUE INDEX artifact_folders_by_issue ON artifact_folders(issue,id);
CREATE VIEW review_artifact_versions AS SELECT issue,id,name,'file' AS kind FROM artifact_versions UNION ALL SELECT issue,id,name,'folder' FROM artifact_folders;
CREATE TABLE review_submissions (
    issue TEXT NOT NULL,
    revision INTEGER NOT NULL REFERENCES review_requirements(revision),
    entry INTEGER NOT NULL CHECK(entry>0),
    submission_version INTEGER NOT NULL CHECK(submission_version>entry),
    artifact_version TEXT NOT NULL,
    request_id TEXT,
    kind TEXT NOT NULL,
    file_id TEXT GENERATED ALWAYS AS (CASE WHEN kind='file' THEN artifact_version END),
    folder_id TEXT GENERATED ALWAYS AS (CASE WHEN kind='folder' THEN artifact_version END),
    PRIMARY KEY(issue,revision,entry,submission_version),
    UNIQUE(issue,request_id),
    FOREIGN KEY(revision,kind) REFERENCES review_requirements(revision,kind),
    FOREIGN KEY(issue,file_id) REFERENCES artifact_versions(issue,id),
    FOREIGN KEY(issue,folder_id) REFERENCES artifact_folders(issue,id)
) STRICT;

CREATE TABLE review_acceptances (
    issue TEXT NOT NULL,
    revision INTEGER NOT NULL,
    entry INTEGER NOT NULL,
    submission_version INTEGER NOT NULL,
    accepted_version INTEGER NOT NULL CHECK(accepted_version>submission_version),
    actor TEXT NOT NULL,
    PRIMARY KEY(issue,entry),
    FOREIGN KEY(issue,revision,entry,submission_version)
        REFERENCES review_submissions(issue,revision,entry,submission_version)
) STRICT;

PRAGMA user_version=14;
