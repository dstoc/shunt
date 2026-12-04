CREATE TABLE claim_handoffs (
    claim_id TEXT PRIMARY KEY NOT NULL REFERENCES claims(id),
    base_version INTEGER NOT NULL CHECK (base_version > 0),
    blockers TEXT NOT NULL
) STRICT;
