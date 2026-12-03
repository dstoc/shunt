-- Primary and related activity capture the definition of the issue they describe.
-- Before editable workflows every issue kept its original definition for its whole life.
ALTER TABLE activity ADD COLUMN definition_revision INTEGER REFERENCES workflow_definitions(revision);
ALTER TABLE activity_related ADD COLUMN definition_revision INTEGER REFERENCES workflow_definitions(revision);

UPDATE activity SET definition_revision=
    (SELECT workflow_revision FROM issues WHERE id=activity.issue_id);
UPDATE activity_related SET definition_revision=
    (SELECT workflow_revision FROM issues WHERE id=activity_related.issue_id);

CREATE TRIGGER capture_activity_definition
AFTER INSERT ON activity
WHEN NEW.definition_revision IS NULL
BEGIN
    UPDATE activity SET definition_revision=
        (SELECT workflow_revision FROM issues WHERE id=NEW.issue_id)
    WHERE sequence=NEW.sequence;
END;

CREATE TRIGGER capture_related_definition
AFTER INSERT ON activity_related
WHEN NEW.definition_revision IS NULL
BEGIN
    UPDATE activity_related SET definition_revision=
        (SELECT workflow_revision FROM issues WHERE id=NEW.issue_id)
    WHERE issue_id=NEW.issue_id AND sequence=NEW.sequence;
END;
