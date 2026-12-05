CREATE TABLE project_state_agent_settings (
    project_id TEXT NOT NULL REFERENCES projects(id),
    state_id TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK (revision > 0),
    pairs TEXT NOT NULL CHECK (length(CAST(pairs AS BLOB)) BETWEEN 2 AND 16384),
    PRIMARY KEY (project_id, state_id)
) STRICT;
