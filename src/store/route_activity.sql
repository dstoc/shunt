-- Keep queue exits in the same transaction as issue, workflow or policy changes.
-- Comment append can advance a fresh route before its version-only write.
CREATE TRIGGER withdraw_changed_issue_route
AFTER UPDATE OF version,task,workflow_id,workflow_state,state_entry_version ON issues
WHEN (OLD.version,OLD.task,OLD.workflow_id,OLD.workflow_state,OLD.state_entry_version)
    IS NOT (NEW.version,NEW.task,NEW.workflow_id,NEW.workflow_state,NEW.state_entry_version)
  AND (
     (OLD.task,OLD.workflow_id,OLD.workflow_state,OLD.state_entry_version)
       IS NOT (NEW.task,NEW.workflow_id,NEW.workflow_state,NEW.state_entry_version)
     OR NOT EXISTS(SELECT 1 FROM agent_routes WHERE issue_id=NEW.id AND issue_version=NEW.version)
  )
BEGIN
    INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version,route_actor,definition_revision)
    SELECT 'route_exited','server',NEW.id,OLD.workflow_state,NEW.version,
           CASE outcome WHEN 'external_actor' THEN target WHEN 'any_actor' THEN '*' END,
           -- Exits describe the source graph even after an issue changes workflow.
           (SELECT revision FROM workflow_heads WHERE id=OLD.workflow_id)
    FROM agent_routes
    WHERE issue_id=NEW.id AND outcome IN ('agent','external_actor','user','any_user','any_actor');
    DELETE FROM agent_routes WHERE issue_id=NEW.id;
END;

CREATE TRIGGER withdraw_changed_policy_routes AFTER UPDATE OF revision,source ON routing_policy
WHEN (OLD.revision,OLD.source) IS NOT (NEW.revision,NEW.source)
BEGIN
    INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version,route_actor)
    SELECT 'route_exited','server',issue_id,state_id,issue_version, CASE outcome WHEN 'external_actor' THEN target WHEN 'any_actor' THEN '*' END FROM agent_routes
    WHERE outcome IN ('agent','external_actor','user','any_user','any_actor');
    DELETE FROM agent_routes;
END;

CREATE TRIGGER withdraw_removed_policy_routes AFTER DELETE ON routing_policy
BEGIN
    INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version,route_actor)
    SELECT 'route_exited','server',issue_id,state_id,issue_version, CASE outcome WHEN 'external_actor' THEN target WHEN 'any_actor' THEN '*' END FROM agent_routes
    WHERE outcome IN ('agent','external_actor','user','any_user','any_actor');
    DELETE FROM agent_routes;
END;

CREATE TRIGGER withdraw_changed_workflow_routes AFTER UPDATE OF revision ON workflow_heads
WHEN OLD.revision != NEW.revision
BEGIN
    INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version,route_actor)
    SELECT 'route_exited','server',issue_id,state_id,issue_version, CASE outcome WHEN 'external_actor' THEN target WHEN 'any_actor' THEN '*' END FROM agent_routes
    WHERE workflow_id=NEW.id AND outcome IN ('agent','external_actor','user','any_user','any_actor');
    DELETE FROM agent_routes WHERE workflow_id=NEW.id;
END;

CREATE TRIGGER withdraw_archived_project_routes AFTER UPDATE OF archived ON projects
WHEN OLD.archived=0 AND NEW.archived=1
BEGIN
    INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version,route_actor)
    SELECT 'route_exited','server',issue_id,state_id,issue_version,
           CASE outcome WHEN 'external_actor' THEN target WHEN 'any_actor' THEN '*' END
    FROM agent_routes WHERE project_id=NEW.id
      AND outcome IN ('agent','external_actor','user','any_user','any_actor');
    DELETE FROM agent_routes WHERE project_id=NEW.id;
END;

CREATE INDEX actor_route_boundaries ON activity(issue_id,sequence)
    WHERE kind IN ('route_entered','route_exited');

-- Scope is independent of the policy result. A grant replacement fences
-- existing streams; it does not invalidate the canonical policy decision.
CREATE VIEW effective_actor_grant_projects AS
SELECT p.id AS project_id,g.grant_id,g.integration_id,k.actor
FROM integration_key k JOIN external_project_grants g ON g.integration_id=k.id
JOIN projects p ON true
WHERE k.credential_id IS NOT NULL
  AND NOT EXISTS(SELECT 1 FROM restore_control WHERE restore_id IS NOT NULL)
  AND g.generation=(SELECT max(n.generation) FROM external_project_grants n WHERE n.integration_id=k.id)
  AND (g.scope='all' OR (g.scope='selected' AND EXISTS(
      SELECT 1 FROM external_project_grant_members m
      WHERE m.grant_id=g.grant_id AND m.project_id=p.id)));

-- One canonical, fresh observation may qualify more than one integration.
CREATE VIEW actor_route_projection AS
SELECT i.project_id,i.id AS issue_id,i.number,h.revision,i.workflow_state,i.state_entry_version,
       i.version,scope.grant_id,scope.actor AS route_actor,scope.integration_id
FROM agent_routes r JOIN issues i ON i.id=r.issue_id
JOIN effective_actor_grant_projects scope ON scope.project_id=i.project_id
JOIN projects pmeta ON pmeta.id=i.project_id AND pmeta.archived=0
JOIN workflow_heads h ON h.id=i.workflow_id
JOIN current_workflow_states s ON (s.workflow_id,s.id)=(i.workflow_id,i.workflow_state)
JOIN routing_policy p ON p.singleton=1
WHERE p.source IS NOT NULL AND r.project_id=i.project_id
  AND (r.issue_version,r.state_entry_version,r.workflow_id,r.state_id,r.workflow_revision,r.policy_revision)
    =(i.version,i.state_entry_version,i.workflow_id,i.workflow_state,h.revision,p.revision)
  AND (r.outcome='any_actor' OR (r.outcome='external_actor' AND r.target=scope.actor))
  AND s.kind='active' AND i.duplicate_of IS NULL AND i.manually_parked=0
  AND NOT EXISTS(SELECT 1 FROM claims c WHERE c.issue_id=i.id AND c.outcome IS NULL)
  AND NOT EXISTS(SELECT 1 FROM direct_blockers b WHERE b.dependent=i.id AND NOT b.complete AND NOT b.withdrawn);

CREATE VIEW current_actor_routes AS
SELECT r.* FROM actor_route_projection r JOIN configured_project p ON p.id=r.project_id;

-- Audience attribution belongs to the event, not the current key or grant.
-- Triggered writes use the exact audience within the original transaction.
CREATE TABLE actor_route_activity (
    sequence INTEGER NOT NULL REFERENCES activity(sequence) ON DELETE CASCADE,
    issue_id TEXT NOT NULL REFERENCES issues(id),
    grant_id TEXT NOT NULL REFERENCES external_project_grants(grant_id),
    project_id TEXT NOT NULL REFERENCES projects(id),
    related INTEGER NOT NULL DEFAULT 0 CHECK(related IN (0,1)),
    PRIMARY KEY(grant_id,project_id,related,sequence,issue_id)
) STRICT;
CREATE INDEX actor_route_activity_subject ON actor_route_activity(issue_id,sequence);

CREATE TRIGGER capture_primary_actor_audience AFTER INSERT ON activity
WHEN NEW.issue_id IS NOT NULL
  AND NEW.kind NOT IN ('issue_runner_opted_in','issue_runner_opted_out')
BEGIN
    INSERT INTO actor_route_activity(sequence,issue_id,grant_id,project_id)
    SELECT NEW.sequence,NEW.issue_id,a.grant_id,a.project_id
    FROM effective_actor_grant_projects a JOIN issues i ON i.project_id=a.project_id
    WHERE i.id=NEW.issue_id AND NEW.kind IN ('route_entered','route_exited')
      AND (NEW.route_actor='*' OR a.actor=NEW.route_actor)
    UNION ALL
    SELECT NEW.sequence,NEW.issue_id,r.grant_id,r.project_id FROM actor_route_projection r
    WHERE NEW.kind NOT IN ('route_entered','route_exited')
      AND r.issue_id=NEW.issue_id AND r.version=NEW.issue_version AND r.workflow_state IS NEW.workflow_state;
END;

CREATE TRIGGER capture_related_actor_audience AFTER INSERT ON activity_related
BEGIN
    INSERT INTO actor_route_activity(sequence,issue_id,grant_id,project_id,related)
    SELECT NEW.sequence,NEW.issue_id,r.grant_id,r.project_id,1 FROM actor_route_projection r
    WHERE r.issue_id=NEW.issue_id AND r.version=NEW.issue_version AND r.workflow_state IS NEW.workflow_state;
END;
