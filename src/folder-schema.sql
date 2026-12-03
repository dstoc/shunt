CREATE TABLE artifact_folders (
    id TEXT PRIMARY KEY,
    issue TEXT NOT NULL REFERENCES issues(id),
    name TEXT NOT NULL,
    request_id TEXT NOT NULL,
    base_version INTEGER NOT NULL CHECK(base_version>0),
    state_entry_version INTEGER,
    manifest_sha256 BLOB NOT NULL CHECK(length(manifest_sha256)=32),
    UNIQUE(issue,request_id),
    UNIQUE(issue,name,base_version)
) STRICT;

CREATE TABLE artifact_folder_members (
    folder TEXT NOT NULL REFERENCES artifact_folders(id),
    path TEXT NOT NULL,
    bytes INTEGER NOT NULL CHECK(bytes BETWEEN 0 AND 65536),
    sha256 BLOB NOT NULL REFERENCES artifact_blobs(sha256),
    PRIMARY KEY(folder,path)
) STRICT;

PRAGMA user_version=13;
