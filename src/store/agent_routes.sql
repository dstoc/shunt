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
        'undefined', 'conflicting', 'invalid', 'evaluation_failed', 'actor_pickup_unsupported'
    )),
    target TEXT,
    grant_id TEXT REFERENCES external_project_grants(grant_id),
    CHECK ((target IS NOT NULL) = (outcome IN ('external_actor', 'user'))),
    -- configured_project fixes the configured project ID to 'default'.
    CHECK (outcome <> 'actor_pickup_unsupported' OR project_id <> 'default'),
    CHECK ((grant_id IS NOT NULL) = (project_id <> 'default' AND outcome='external_actor')),
    CHECK (grant_id IS NULL OR target IS 'tracer')
) STRICT;

CREATE INDEX qualified_actor_route_scope ON agent_routes(project_id,grant_id)
    WHERE grant_id IS NOT NULL;
