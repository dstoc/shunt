CREATE TABLE issue_comments (
    issue_id TEXT NOT NULL REFERENCES issues(id),
    issue_version INTEGER NOT NULL CHECK (issue_version > 1),
    sequence INTEGER NOT NULL UNIQUE REFERENCES activity(sequence),
    request_id TEXT NOT NULL UNIQUE,
    base_version INTEGER CHECK (base_version > 0 AND issue_version = base_version+1),
    body TEXT NOT NULL CHECK (length(CAST(body AS BLOB)) BETWEEN 1 AND 4096),
    PRIMARY KEY (issue_id,issue_version)
) STRICT;
