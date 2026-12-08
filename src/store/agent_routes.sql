-- Include after issues in the current schema when agent pickup is wired.
CREATE TABLE agent_routes (
    issue_id TEXT PRIMARY KEY REFERENCES issues(id) ON DELETE CASCADE,
    issue_version INTEGER NOT NULL,
    state_entry_version INTEGER NOT NULL,
    project_id TEXT NOT NULL,
    workflow_id TEXT NOT NULL,
    state_id TEXT NOT NULL,
    workflow_revision INTEGER NOT NULL,
    policy_revision INTEGER NOT NULL CHECK (policy_revision > 0),
    decision_id TEXT NOT NULL UNIQUE,
    outcome TEXT NOT NULL CHECK (outcome IN (
        'agent', 'external_actor', 'user', 'any_user', 'any_actor',
        'undefined', 'conflicting', 'invalid', 'evaluation_failed'
    )),
    target TEXT,
    pairs TEXT,
    CHECK ((target IS NOT NULL) = (outcome IN ('external_actor', 'user'))),
    CHECK ((pairs IS NOT NULL) = (outcome = 'agent')),
    CHECK (pairs IS NULL OR (json_valid(pairs) AND json_type(pairs) = 'array'
        AND json_array_length(pairs) > 0 AND length(CAST(pairs AS BLOB)) <= 16384))
) STRICT;

CREATE INDEX agent_routes_project ON agent_routes(project_id, outcome, target);

CREATE INDEX agent_routes_launch_scopes
    ON agent_routes(project_id,policy_revision,workflow_id,state_id,workflow_revision)
    WHERE outcome='agent';
