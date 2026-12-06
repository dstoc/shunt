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
    INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version,route_actor,route_project_id,route_grant_id)
    SELECT 'route_exited','server',NEW.id,OLD.workflow_state,NEW.version, CASE outcome WHEN 'external_actor' THEN target WHEN 'any_actor' THEN 'tracer' END,
           CASE WHEN grant_id IS NOT NULL THEN project_id END,grant_id FROM agent_routes
    WHERE issue_id=NEW.id AND outcome IN ('agent','external_actor','user','any_user','any_actor');
    DELETE FROM agent_routes WHERE issue_id=NEW.id;
END;

CREATE TRIGGER withdraw_changed_policy_routes AFTER UPDATE OF revision,source ON routing_policy
WHEN (OLD.revision,OLD.source) IS NOT (NEW.revision,NEW.source)
BEGIN
    INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version,route_actor,route_project_id,route_grant_id)
    SELECT 'route_exited','server',issue_id,state_id,issue_version, CASE outcome WHEN 'external_actor' THEN target WHEN 'any_actor' THEN 'tracer' END,
           CASE WHEN grant_id IS NOT NULL THEN project_id END,grant_id FROM agent_routes
    WHERE outcome IN ('agent','external_actor','user','any_user','any_actor');
    DELETE FROM agent_routes;
END;

CREATE TRIGGER withdraw_removed_policy_routes AFTER DELETE ON routing_policy
BEGIN
    INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version,route_actor,route_project_id,route_grant_id)
    SELECT 'route_exited','server',issue_id,state_id,issue_version, CASE outcome WHEN 'external_actor' THEN target WHEN 'any_actor' THEN 'tracer' END,
           CASE WHEN grant_id IS NOT NULL THEN project_id END,grant_id FROM agent_routes
    WHERE outcome IN ('agent','external_actor','user','any_user','any_actor');
    DELETE FROM agent_routes;
END;

CREATE TRIGGER withdraw_changed_workflow_routes AFTER UPDATE OF revision ON workflow_heads
WHEN OLD.revision != NEW.revision
BEGIN
    INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version,route_actor,route_project_id,route_grant_id)
    SELECT 'route_exited','server',issue_id,state_id,issue_version, CASE outcome WHEN 'external_actor' THEN target WHEN 'any_actor' THEN 'tracer' END,
           CASE WHEN grant_id IS NOT NULL THEN project_id END,grant_id FROM agent_routes
    WHERE workflow_id=NEW.id AND outcome IN ('agent','external_actor','user','any_user','any_actor');
    DELETE FROM agent_routes WHERE workflow_id=NEW.id;
END;

CREATE TRIGGER withdraw_archived_project_routes AFTER UPDATE OF archived ON projects
WHEN OLD.archived=0 AND NEW.archived=1
BEGIN
    INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version,route_actor,route_project_id,route_grant_id)
    SELECT 'route_exited','server',issue_id,state_id,issue_version,
           CASE outcome WHEN 'external_actor' THEN target WHEN 'any_actor' THEN 'tracer' END,
           CASE WHEN grant_id IS NOT NULL THEN project_id END,grant_id
    FROM agent_routes WHERE project_id=NEW.id
      AND outcome IN ('agent','external_actor','user','any_user','any_actor');
    DELETE FROM agent_routes WHERE project_id=NEW.id;
END;

-- Every new grant generation ends the previous qualified subscription. Drop
-- its decisions without attributing old-generation exits to the new one.
CREATE TRIGGER withdraw_grant_routes AFTER INSERT ON external_project_grants
BEGIN
    DELETE FROM agent_routes WHERE grant_id IS NOT NULL
        OR (NEW.scope='all' AND outcome='actor_pickup_unsupported');
END;

-- An explicit grant writes members after its generation row. Reconsider
-- held destinations only in newly granted projects.
CREATE TRIGGER reconsider_selected_actor_routes AFTER INSERT ON external_project_grant_members
WHEN NEW.generation=(SELECT max(generation) FROM external_project_grants)
BEGIN
    DELETE FROM agent_routes WHERE project_id=NEW.project_id
        AND outcome='actor_pickup_unsupported';
END;

-- Capture the actor at emission time so historical replay never joins a newer route.
CREATE TRIGGER capture_activity_route_actor AFTER INSERT ON activity
WHEN NEW.route_actor IS NULL AND NEW.issue_id IS NOT NULL
  AND NEW.kind NOT IN ('route_entered','route_exited','issue_runner_opted_in','issue_runner_opted_out')
BEGIN
    UPDATE activity SET (route_actor,route_project_id,route_grant_id)=(
        SELECT route_actor,CASE WHEN grant_id IS NOT NULL THEN project_id END,grant_id
        FROM actor_route_projection
        WHERE issue_id=NEW.issue_id AND version=NEW.issue_version AND workflow_state IS NEW.workflow_state
    ) WHERE sequence=NEW.sequence;
END;

-- The live queue and activity capture share the same freshness checks.
CREATE VIEW actor_route_projection AS
SELECT i.project_id,i.id AS issue_id,i.number,h.revision,i.workflow_state,i.state_entry_version,i.version,r.grant_id,
       CASE r.outcome WHEN 'external_actor' THEN r.target WHEN 'any_actor' THEN 'tracer' END AS route_actor
FROM agent_routes r JOIN issues i ON i.id=r.issue_id
JOIN projects metadata ON metadata.id=i.project_id AND metadata.archived=0
JOIN workflow_heads h ON h.id=i.workflow_id
JOIN current_workflow_states s ON (s.workflow_id,s.id)=(i.workflow_id,i.workflow_state)
JOIN routing_policy p ON p.singleton=1
WHERE p.source IS NOT NULL AND r.project_id=i.project_id
  AND (EXISTS(SELECT 1 FROM configured_project project WHERE project.id=i.project_id)
       OR EXISTS(SELECT 1 FROM current_qualified_route_grants grant_route
                 WHERE grant_route.issue_id=r.issue_id))
  AND (r.issue_version,r.state_entry_version,r.workflow_id,r.state_id,r.workflow_revision,r.policy_revision)
    =(i.version,i.state_entry_version,i.workflow_id,i.workflow_state,h.revision,p.revision)
  AND r.outcome IN ('external_actor','any_actor')
  AND s.kind='active' AND i.duplicate_of IS NULL AND i.manually_parked=0
  AND NOT EXISTS(SELECT 1 FROM claims c WHERE c.issue_id=i.id AND c.outcome IS NULL)
  AND NOT EXISTS(SELECT 1 FROM direct_blockers b WHERE b.dependent=i.id AND NOT b.complete AND NOT b.withdrawn);

-- The configured-project subscription remains independent of qualified grants.
CREATE VIEW current_actor_routes AS
SELECT r.* FROM actor_route_projection r JOIN configured_project p ON p.id=r.project_id;

CREATE VIEW current_qualified_route_grants AS
SELECT r.issue_id FROM agent_routes r
JOIN issues i ON (i.id,i.project_id)=(r.issue_id,r.project_id)
JOIN projects p ON p.id=i.project_id
JOIN external_project_grants g ON g.grant_id=r.grant_id
WHERE r.project_id<>'default' AND r.outcome='external_actor' AND r.target='tracer'
  AND i.manually_parked=0
  AND g.generation=(SELECT max(generation) FROM external_project_grants)
  AND NOT EXISTS(SELECT 1 FROM restore_control WHERE restore_id IS NOT NULL)
  AND (g.scope='all' OR (g.scope='selected' AND EXISTS(
       SELECT 1 FROM external_project_grant_members m
       WHERE (m.generation,m.project_id)=(g.generation,r.project_id))));

-- Related issues can target a different actor from the primary issue. Record
-- only their own current attribution and retain the original activity sequence.
CREATE TABLE route_activity_related (
    issue_id TEXT NOT NULL,
    sequence INTEGER NOT NULL,
    route_actor TEXT NOT NULL,
    route_project_id TEXT REFERENCES projects(id),
    route_grant_id TEXT REFERENCES external_project_grants(grant_id),
    CHECK ((route_project_id IS NULL AND route_grant_id IS NULL)
        OR (route_project_id IS NOT NULL AND route_project_id<>'default'
            AND route_grant_id IS NOT NULL AND route_actor='tracer')),
    PRIMARY KEY(issue_id,sequence),
    FOREIGN KEY(issue_id,sequence) REFERENCES activity_related(issue_id,sequence) ON DELETE CASCADE
) STRICT;

CREATE TRIGGER capture_related_route_actor AFTER INSERT ON activity_related
BEGIN
    INSERT INTO route_activity_related(issue_id,sequence,route_actor,route_project_id,route_grant_id)
    SELECT NEW.issue_id,NEW.sequence,route_actor,CASE WHEN grant_id IS NOT NULL THEN project_id END,grant_id
    FROM actor_route_projection
    WHERE issue_id=NEW.issue_id AND version=NEW.issue_version AND workflow_state IS NEW.workflow_state;
END;

-- Each branch can seek by exact scope and resume in its own stable order.
CREATE INDEX qualified_primary_actor_activity ON activity(route_project_id,route_grant_id,sequence)
    WHERE route_grant_id IS NOT NULL;
CREATE INDEX qualified_related_actor_activity ON route_activity_related(route_project_id,route_grant_id,sequence,issue_id)
    WHERE route_grant_id IS NOT NULL;
