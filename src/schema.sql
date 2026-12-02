CREATE TABLE issues (
    number INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    request_id TEXT NOT NULL UNIQUE,
    task TEXT NOT NULL,
    version INTEGER NOT NULL DEFAULT 1
) STRICT;

CREATE TABLE runs (
    id TEXT PRIMARY KEY,
    issue_id TEXT NOT NULL UNIQUE REFERENCES issues(id),
    runner TEXT NOT NULL,
    seed_id TEXT NOT NULL,
    launch TEXT NOT NULL,
    execution_id TEXT,
    finish TEXT,
    receipt TEXT,
    CHECK ((finish IS NULL) = (receipt IS NULL)),
    CHECK (finish IS NULL OR execution_id IS NOT NULL)
) STRICT;
CREATE UNIQUE INDEX one_runner_slot ON runs(runner) WHERE finish IS NULL;

CREATE TABLE run_logs (
    run_id TEXT NOT NULL REFERENCES runs(id),
    sequence INTEGER NOT NULL,
    chunk TEXT NOT NULL,
    PRIMARY KEY(run_id, sequence)
) STRICT;

CREATE TABLE activity (
    sequence INTEGER PRIMARY KEY,
    timestamp INTEGER NOT NULL DEFAULT (unixepoch()),
    kind TEXT NOT NULL,
    actor TEXT NOT NULL,
    issue_id TEXT NOT NULL REFERENCES issues(id),
    run_id TEXT REFERENCES runs(id),
    workflow_state TEXT NOT NULL
) STRICT;
PRAGMA user_version = 1;
