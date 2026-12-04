-- Keep queue exits in the same transaction as issue, workflow or policy changes.
CREATE TRIGGER withdraw_changed_issue_route AFTER UPDATE OF version,workflow_id,workflow_state,state_entry_version ON issues
WHEN (OLD.version,OLD.workflow_id,OLD.workflow_state,OLD.state_entry_version)
    IS NOT (NEW.version,NEW.workflow_id,NEW.workflow_state,NEW.state_entry_version)
BEGIN
    INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version,route_actor)
    SELECT 'route_exited','server',NEW.id,OLD.workflow_state,NEW.version, CASE outcome WHEN 'external_actor' THEN target WHEN 'any_actor' THEN 'tracer' END FROM agent_routes
    WHERE issue_id=NEW.id AND outcome IN ('agent','external_actor','user','any_user','any_actor');
    DELETE FROM agent_routes WHERE issue_id=NEW.id;
END;

CREATE TRIGGER withdraw_changed_policy_routes AFTER UPDATE OF revision ON routing_policy
WHEN OLD.revision != NEW.revision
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

-- Capture the actor at emission time so historical replay never joins a newer route.
CREATE TRIGGER capture_activity_route_actor AFTER INSERT ON activity
WHEN NEW.route_actor IS NULL AND NEW.issue_id IS NOT NULL
  AND NEW.kind NOT IN ('route_entered','route_exited')
BEGIN
    UPDATE activity SET route_actor=(
        SELECT CASE outcome WHEN 'external_actor' THEN target WHEN 'any_actor' THEN 'tracer' END
        FROM agent_routes WHERE issue_id=NEW.issue_id AND issue_version=NEW.issue_version
    ) WHERE sequence=NEW.sequence;
END;
