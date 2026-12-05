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
    INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version,route_actor)
    SELECT 'route_exited','server',NEW.id,OLD.workflow_state,NEW.version, CASE outcome WHEN 'external_actor' THEN target WHEN 'any_actor' THEN 'tracer' END FROM agent_routes
    WHERE issue_id=NEW.id AND outcome IN ('agent','external_actor','user','any_user','any_actor');
    DELETE FROM agent_routes WHERE issue_id=NEW.id;
END;

CREATE TRIGGER withdraw_changed_policy_routes AFTER UPDATE OF revision,source ON routing_policy
WHEN (OLD.revision,OLD.source) IS NOT (NEW.revision,NEW.source)
BEGIN
    INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version,route_actor)
    SELECT 'route_exited','server',issue_id,state_id,issue_version, CASE outcome WHEN 'external_actor' THEN target WHEN 'any_actor' THEN 'tracer' END FROM agent_routes
    WHERE outcome IN ('agent','external_actor','user','any_user','any_actor');
    DELETE FROM agent_routes;
END;

CREATE TRIGGER withdraw_removed_policy_routes AFTER DELETE ON routing_policy
BEGIN
    INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version,route_actor)
    SELECT 'route_exited','server',issue_id,state_id,issue_version, CASE outcome WHEN 'external_actor' THEN target WHEN 'any_actor' THEN 'tracer' END FROM agent_routes
    WHERE outcome IN ('agent','external_actor','user','any_user','any_actor');
    DELETE FROM agent_routes;
END;

CREATE TRIGGER withdraw_changed_workflow_routes AFTER UPDATE OF revision ON workflow_heads
WHEN OLD.revision != NEW.revision
BEGIN
    INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version,route_actor)
    SELECT 'route_exited','server',issue_id,state_id,issue_version, CASE outcome WHEN 'external_actor' THEN target WHEN 'any_actor' THEN 'tracer' END FROM agent_routes
    WHERE workflow_id=NEW.id AND outcome IN ('agent','external_actor','user','any_user','any_actor');
    DELETE FROM agent_routes WHERE workflow_id=NEW.id;
END;

CREATE TRIGGER withdraw_archived_project_routes AFTER UPDATE OF archived ON projects
WHEN OLD.archived=0 AND NEW.archived=1
BEGIN
    INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version,route_actor)
    SELECT 'route_exited','server',issue_id,state_id,issue_version,
           CASE outcome WHEN 'external_actor' THEN target WHEN 'any_actor' THEN 'tracer' END
    FROM agent_routes WHERE project_id=NEW.id
      AND outcome IN ('agent','external_actor','user','any_user','any_actor');
    DELETE FROM agent_routes WHERE project_id=NEW.id;
END;

-- Capture the actor at emission time so historical replay never joins a newer route.
CREATE TRIGGER capture_activity_route_actor AFTER INSERT ON activity
WHEN NEW.route_actor IS NULL AND NEW.issue_id IS NOT NULL
  AND NEW.kind NOT IN ('route_entered','route_exited')
BEGIN
    UPDATE activity SET route_actor=(
        SELECT route_actor FROM current_actor_routes
        WHERE issue_id=NEW.issue_id AND version=NEW.issue_version AND workflow_state IS NEW.workflow_state
    ) WHERE sequence=NEW.sequence;
END;

-- The live queue and activity capture share the same freshness checks.
CREATE VIEW current_actor_routes AS
SELECT i.id AS issue_id,i.number,h.revision,i.workflow_state,i.state_entry_version,i.version,
       CASE r.outcome WHEN 'external_actor' THEN r.target WHEN 'any_actor' THEN 'tracer' END AS route_actor
FROM agent_routes r JOIN issues i ON i.id=r.issue_id
JOIN configured_project project ON project.id=i.project_id AND project.id=r.project_id
JOIN projects metadata ON metadata.id=project.id AND metadata.archived=0
JOIN workflow_heads h ON h.id=i.workflow_id
JOIN current_workflow_states s ON (s.workflow_id,s.id)=(i.workflow_id,i.workflow_state)
JOIN routing_policy p ON p.singleton=1
WHERE p.source IS NOT NULL
  AND (r.issue_version,r.state_entry_version,r.workflow_id,r.state_id,r.workflow_revision,r.policy_revision)
    =(i.version,i.state_entry_version,i.workflow_id,i.workflow_state,h.revision,p.revision)
  AND r.outcome IN ('external_actor','any_actor')
  AND s.kind='active' AND i.duplicate_of IS NULL
  AND NOT EXISTS(SELECT 1 FROM claims c WHERE c.issue_id=i.id AND c.outcome IS NULL)
  AND NOT EXISTS(SELECT 1 FROM direct_blockers b WHERE b.dependent=i.id AND NOT b.complete AND NOT b.withdrawn);

-- Related issues can target a different actor from the primary issue. Record
-- only their own current attribution and retain the original activity sequence.
CREATE TABLE route_activity_related (
    issue_id TEXT NOT NULL,
    sequence INTEGER NOT NULL,
    route_actor TEXT NOT NULL,
    PRIMARY KEY(issue_id,sequence),
    FOREIGN KEY(issue_id,sequence) REFERENCES activity_related(issue_id,sequence) ON DELETE CASCADE
) STRICT;

CREATE TRIGGER capture_related_route_actor AFTER INSERT ON activity_related
BEGIN
    INSERT INTO route_activity_related(issue_id,sequence,route_actor)
    SELECT NEW.issue_id,NEW.sequence,route_actor FROM current_actor_routes
    WHERE issue_id=NEW.issue_id AND version=NEW.issue_version AND workflow_state IS NEW.workflow_state;
END;
