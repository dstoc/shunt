CREATE INDEX actor_activity_sequence ON activity_related(sequence, issue_id);
CREATE INDEX actor_activity_issues ON issues(workflow_revision, workflow_state, id);
PRAGMA user_version=16;
