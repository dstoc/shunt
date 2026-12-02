CREATE TABLE prompt_versions (
    sequence INTEGER PRIMARY KEY,
    item TEXT NOT NULL, revision INTEGER NOT NULL CHECK(revision > 0),
    workflow_revision INTEGER, state TEXT, name TEXT NOT NULL, body TEXT,
    CHECK ((workflow_revision IS NULL) = (state IS NULL)),
    FOREIGN KEY(workflow_revision,state) REFERENCES workflow_states(revision,id),
    UNIQUE(item,revision)
) STRICT;

CREATE TABLE journal_entries (
    workflow_revision INTEGER NOT NULL, state TEXT NOT NULL, revision INTEGER NOT NULL CHECK(revision > 0),
    run_id TEXT NOT NULL REFERENCES runs(id), request_id TEXT NOT NULL, body TEXT NOT NULL,
    FOREIGN KEY(workflow_revision,state) REFERENCES workflow_states(revision,id),
    PRIMARY KEY(workflow_revision,state,revision), UNIQUE(run_id,request_id)
) STRICT;

PRAGMA user_version=11;
