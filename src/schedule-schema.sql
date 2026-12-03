CREATE TABLE schedule_control (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    revision INTEGER NOT NULL CHECK(revision >= 0),
    paused INTEGER NOT NULL CHECK(paused IN (0,1))
) STRICT;
INSERT INTO schedule_control VALUES(1,0,0);

CREATE TABLE schedule (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    expression TEXT NOT NULL,
    timezone TEXT NOT NULL,
    task TEXT NOT NULL,
    enabled INTEGER NOT NULL CHECK(enabled IN (0,1)),
    considered_through INTEGER NOT NULL,
    next_due INTEGER,
    searched_through INTEGER,
    workflow_revision INTEGER NOT NULL,
    initial_state TEXT NOT NULL,
    FOREIGN KEY(workflow_revision,initial_state) REFERENCES workflow_states(revision,id),
    CHECK(next_due IS NULL OR next_due > considered_through)
) STRICT;

CREATE TABLE schedule_receipts (
    utc_minute INTEGER PRIMARY KEY,
    disposition TEXT NOT NULL CHECK(disposition IN ('created','skipped_overlap')),
    issue_id TEXT UNIQUE REFERENCES issues(id),
    CHECK((issue_id IS NOT NULL) = (disposition = 'created'))
) STRICT;
CREATE INDEX latest_timer_issue ON schedule_receipts(utc_minute DESC)
    WHERE issue_id IS NOT NULL;
CREATE TABLE manual_schedule_receipts (
    issue_number INTEGER PRIMARY KEY REFERENCES issues(number),
    request_id TEXT NOT NULL UNIQUE
) STRICT;
PRAGMA user_version=13;
