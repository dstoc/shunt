CREATE TABLE action_requirements (
    revision INTEGER NOT NULL,
    source TEXT NOT NULL,
    action TEXT NOT NULL CHECK(action='activate'),
    kind TEXT NOT NULL CHECK(kind IN ('file','folder')),
    name TEXT NOT NULL,
    PRIMARY KEY(revision,source,action),
    FOREIGN KEY(revision,source) REFERENCES workflow_states(revision,id)
) STRICT;

CREATE TABLE transition_evidence (
    sequence INTEGER PRIMARY KEY REFERENCES activity(sequence),
    issue TEXT NOT NULL REFERENCES issues(id),
    file_id TEXT REFERENCES artifact_versions(id),
    folder_id TEXT REFERENCES artifact_folders(id),
    CHECK((file_id IS NULL) <> (folder_id IS NULL))
) STRICT;
CREATE INDEX evidence_by_issue ON transition_evidence(issue,sequence);
PRAGMA user_version=14;
