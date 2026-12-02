CREATE TABLE artifact_blobs (
    sha256 BLOB PRIMARY KEY CHECK(length(sha256)=32),
    content BLOB NOT NULL CHECK(length(content)<=65536)
) STRICT;

-- Each row also serves as the immutable receipt for its submit request.
CREATE TABLE artifact_versions (
    id TEXT PRIMARY KEY,
    issue TEXT NOT NULL REFERENCES issues(id),
    name TEXT NOT NULL,
    request_id TEXT NOT NULL,
    base_version INTEGER NOT NULL CHECK(base_version>0),
    state_entry_version INTEGER,
    sha256 BLOB NOT NULL REFERENCES artifact_blobs(sha256),
    UNIQUE(issue,request_id),
    -- The last publication by issue version is the current pointer for the name.
    UNIQUE(issue,name,base_version)
) STRICT;

PRAGMA user_version=10;
