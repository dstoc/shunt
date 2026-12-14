-- 91 (v0.4.9) -> 92. The child identity is independent of duplicate resolution.
CREATE TABLE issue_parents (
    child TEXT PRIMARY KEY REFERENCES issues(id),
    parent TEXT NOT NULL REFERENCES issues(id),
    CHECK(child<>parent)
) STRICT;
CREATE INDEX issue_children ON issue_parents(parent,child);

CREATE TABLE issue_parent_history (
    sequence INTEGER PRIMARY KEY REFERENCES activity(sequence),
    child TEXT NOT NULL REFERENCES issues(id),
    old_parent TEXT REFERENCES issues(id),
    new_parent TEXT REFERENCES issues(id),
    CHECK(old_parent IS NOT new_parent),
    CHECK(child IS NOT old_parent AND child IS NOT new_parent)
) STRICT;
CREATE INDEX issue_parent_versions ON issue_parent_history(child,sequence);

-- Only explicitly declared prerequisites propagate. Child dependencies are
-- appended *after* recursion so a parent waiting for a child never stalls it.
CREATE VIEW issue_dependencies AS
WITH RECURSIVE inherited(dependent,prerequisite,origin) AS (
    SELECT dependent,prerequisite,dependent FROM issue_blockers
    UNION
    SELECT p.child,b.prerequisite,b.origin
    FROM inherited b JOIN issue_parents p ON p.parent=b.dependent
)
SELECT dependent,prerequisite,origin,
       CASE WHEN origin=dependent THEN 'explicit' ELSE 'inherited' END AS kind
FROM inherited
UNION ALL
SELECT parent,child,parent,'child' FROM issue_parents;

-- As in v91, follow aliases on the prerequisite side only. UNION also
-- bounds reads by triggers during a transaction staging a cyclic edit.
DROP VIEW issue_roots;
CREATE VIEW issue_roots AS
    SELECT origin.id, CASE WHEN origin.duplicate_of IS NULL THEN origin.id ELSE (
        WITH RECURSIVE chain(id) AS (
            SELECT origin.duplicate_of UNION
            SELECT i.duplicate_of FROM issues i JOIN chain ON chain.id=i.id WHERE i.duplicate_of IS NOT NULL
        ) SELECT i.id FROM issues i JOIN chain ON chain.id=i.id WHERE i.duplicate_of IS NULL
    ) END AS canonical FROM issues origin;

DROP VIEW direct_blockers;
CREATE VIEW direct_blockers AS
    SELECT b.dependent,b.prerequisite,root.id AS canonical,s.kind IS 'terminal' AS complete,
        EXISTS(WITH RECURSIVE chain(id) AS (
            SELECT b.prerequisite UNION
            SELECT i.duplicate_of FROM chain JOIN issues i ON i.id=chain.id WHERE i.duplicate_of IS NOT NULL
        ) SELECT 1 FROM chain JOIN proposals q ON q.child=chain.id WHERE q.decision='rejected') AS withdrawn,
        b.kind,b.origin
    FROM issue_dependencies b JOIN issue_roots p ON p.id=b.prerequisite JOIN issues root ON root.id=p.canonical
    LEFT JOIN current_workflow_states s ON (s.workflow_id,s.id)=(root.workflow_id,root.workflow_state);

-- Keep the released activity table and its generated columns intact.
DROP VIEW public_issue_change_projection;
CREATE VIEW public_issue_change_projection AS
SELECT i.project_id,a.sequence,i.id AS issue_id,coalesce(a.issue_change_kind,'updated') AS kind
FROM activity a JOIN issues i ON i.id=a.issue_id
WHERE (a.issue_change_kind IS NOT NULL OR a.kind='parent_changed') AND EXISTS (
    SELECT 1 FROM public_issue_birth birth
    WHERE birth.issue_id=a.issue_id AND (
        (a.issue_change_kind='created' AND birth.sequence=a.sequence)
        OR ((a.issue_change_kind='updated' OR a.kind='parent_changed') AND birth.sequence<a.sequence)
    )
);
DROP TRIGGER capture_activity_definition;
CREATE TRIGGER capture_activity_definition
AFTER INSERT ON activity
WHEN NEW.issue_id IS NOT NULL AND NOT (NEW.kind='route_exited' AND NEW.definition_revision IS NOT NULL)
BEGIN
    UPDATE activity SET definition_revision=
        (SELECT h.revision FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id WHERE i.id=NEW.issue_id)
    WHERE sequence=NEW.sequence;
    INSERT INTO issue_change_log(project_id,sequence,issue_id,kind)
    SELECT project_id,sequence,issue_id,kind FROM public_issue_change_projection
        WHERE sequence=NEW.sequence AND (NEW.issue_change_kind IS NOT NULL OR NEW.kind='parent_changed');
END;
