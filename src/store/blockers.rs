//! Declared relations, create receipts, and issue projections for graph edits.
use super::*;
use std::collections::BTreeMap;

const ADDED: &str = "blocking_relations_added";
const REMOVED: &str = "blocking_relations_removed";
const DIRECT_DEPENDENT_LIMIT: usize = 32;

pub(super) fn verify_project_endpoints(db: &Connection) -> anyhow::Result<()> {
    let consistent: bool = db.query_row(
        "SELECT NOT EXISTS (
             SELECT 1 FROM issues alias
             JOIN issues target ON target.id=alias.duplicate_of
             WHERE alias.project_id<>target.project_id
         )",
        [],
        |row| row.get(0),
    )?;
    anyhow::ensure!(consistent, "issue relation crosses projects");
    verify_hierarchy(db)?;
    // Owner set edits record one related endpoint. A latest remove leaves
    // history without an edge; a latest add must still have its exact edge.
    let consistent: bool = db.query_row(
        "WITH RECURSIVE crossing(dependent,prerequisite) AS MATERIALIZED (
             SELECT b.dependent,b.prerequisite FROM issue_blockers b
             JOIN issues d ON d.id=b.dependent JOIN issues p ON p.id=b.prerequisite
             WHERE d.project_id<>p.project_id
         ), edges(source,target) AS NOT MATERIALIZED (
             SELECT dependent,prerequisite FROM issue_blockers UNION ALL
             SELECT id,duplicate_of FROM issues WHERE duplicate_of IS NOT NULL
         ), reach(origin,id) AS (
             SELECT dependent,prerequisite FROM crossing UNION
             SELECT reach.origin,edges.target FROM reach JOIN edges ON edges.source=reach.id
         ), history AS MATERIALIZED (
             SELECT a.issue_id AS dependent,r.issue_id AS prerequisite,a.sequence,
                    a.kind,r.kind AS related_kind,a.actor,a.run_id,a.claim_id,r.run_id AS related_run
             FROM activity_related r JOIN activity a ON a.sequence=r.sequence
             JOIN issues source ON source.id=a.issue_id JOIN issues peer ON peer.id=r.issue_id
             WHERE source.project_id<>peer.project_id
             AND (r.kind IN ('blocking_relations_added','blocking_relations_removed')
                  OR a.kind IN ('blocking_relations_added','blocking_relations_removed'))
         ), latest AS MATERIALIZED (
             SELECT dependent,prerequisite,max(sequence) AS sequence FROM history
             GROUP BY dependent,prerequisite
         )
         SELECT NOT EXISTS(SELECT 1 FROM reach WHERE id=origin)
         AND NOT EXISTS (
             SELECT 1 FROM history h
             WHERE h.kind<>h.related_kind OR h.run_id IS NOT NULL
                OR (NOT EXISTS(SELECT 1 FROM instance_users u WHERE u.id=h.actor
                    AND (u.id='user' OR (u.grant_sequence<h.sequence
                         AND (u.revoke_sequence IS NULL OR u.revoke_sequence>h.sequence))))
                    AND NOT EXISTS(SELECT 1 FROM external_issue_graph_audit g
                        WHERE g.sequence=h.sequence AND g.blocker_issue=h.prerequisite))
                OR h.claim_id IS NOT NULL OR h.related_run IS NOT NULL
                OR EXISTS(SELECT 1 FROM activity_related other WHERE other.sequence=h.sequence
                          AND other.issue_id<>h.prerequisite AND other.kind<>'blocker_resolution_changed')
         )
         AND NOT EXISTS (
             SELECT 1 FROM crossing b LEFT JOIN latest l USING(dependent,prerequisite)
             WHERE l.sequence IS NULL
         )
         AND NOT EXISTS (
             SELECT 1 FROM latest l JOIN activity a ON a.sequence=l.sequence
             WHERE (a.kind='blocking_relations_added') <> EXISTS(
                 SELECT 1 FROM issue_blockers b WHERE b.dependent=l.dependent
                 AND b.prerequisite=l.prerequisite
             )
         )",
        [],
        |row| row.get(0),
    )?;
    anyhow::ensure!(
        consistent,
        "invalid cross-project blocker or missing owner activity"
    );
    Ok(())
}

pub(super) use shunt_api::issues::Blocker;

pub(super) fn blocker_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Blocker> {
    Ok(Blocker {
        issue_id: r.get(0)?,
        canonical_issue_id: r.get(1)?,
        complete: r.get(2)?,
        withdrawn: r.get(3)?,
        kind: r.get(4)?,
        origin: r.get(5)?,
    })
}

pub(super) fn family(db: &Connection, issue: &str) -> Result<(Option<String>, Vec<String>, bool)> {
    let parent = db
        .query_row(
            "SELECT link.parent FROM issue_parents link
             JOIN issues child ON child.id=link.child JOIN issues parent ON parent.id=link.parent
             WHERE link.child=? AND child.project_id=parent.project_id",
            [issue],
            |r| r.get(0),
        )
        .optional()?;
    let mut children = db
        .prepare("SELECT link.child FROM issue_parents link
                  JOIN issues child ON child.id=link.child JOIN issues parent ON parent.id=link.parent
                  WHERE link.parent=? AND child.project_id=parent.project_id ORDER BY link.child LIMIT ?")?
        .query_map(params![issue, DIRECT_DEPENDENT_LIMIT + 1], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let truncated = children.len() > DIRECT_DEPENDENT_LIMIT;
    children.truncate(DIRECT_DEPENDENT_LIMIT);
    Ok((parent, children, truncated))
}

pub(super) fn direct(db: &Connection, issue: &str) -> Result<Vec<Blocker>> {
    let mut stmt = db.prepare(
        "SELECT prerequisite,canonical,complete,withdrawn,kind,origin FROM direct_blockers WHERE dependent=? ORDER BY prerequisite,kind,origin",
    )?;
    Ok(stmt
        .query_map([issue], blocker_row)?
        .collect::<rusqlite::Result<_>>()?)
}

pub(super) fn direct_dependents(db: &Connection, issue: &str) -> Result<(Vec<String>, bool)> {
    let mut stmt = db.prepare(
        "SELECT dependent FROM issue_blockers INDEXED BY issue_dependents
         WHERE prerequisite=? ORDER BY dependent LIMIT ?",
    )?;
    let mut dependents = stmt
        .query_map(params![issue, DIRECT_DEPENDENT_LIMIT + 1], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    let truncated = dependents.len() > DIRECT_DEPENDENT_LIMIT;
    dependents.truncate(DIRECT_DEPENDENT_LIMIT);
    Ok((dependents, truncated))
}

pub(super) fn validate_title(title: &str) -> Result<()> {
    if !shunt_api::issues::valid_title(title) {
        return Err(Error::Invalid("title must contain 1 to 8192 bytes"));
    }
    Ok(())
}

pub(super) fn validate_description(description: Option<&str>) -> Result<()> {
    if description.is_some_and(|text| text.len() > ISSUE_DESCRIPTION_LIMIT) {
        return Err(Error::Invalid("issue description exceeds 8,192 bytes"));
    }
    Ok(())
}

// The caller holds the serialized writer. Walk the graph including the staged edits.
// A cycle introduced by a set edit or a new issue's initial links must contain origin.
// A new edge can close a cycle entirely below the edited issue. Check
// the staged graph, including duplicate hops, before committing any edit.
fn validate(tx: &Connection) -> Result<()> {
    let cycle: bool = tx.query_row(
        "WITH RECURSIVE edges(src,dst) AS (
            SELECT dependent,prerequisite FROM issue_dependencies UNION ALL
            SELECT id,duplicate_of FROM issues WHERE duplicate_of IS NOT NULL
        ), reach(src,dst) AS (
            SELECT src,dst FROM edges UNION
            SELECT r.src,e.dst FROM reach r JOIN edges e ON e.src=r.dst
        ) SELECT EXISTS(SELECT 1 FROM reach WHERE src=dst)",
        [],
        |r| r.get(0),
    )?;
    if cycle {
        return Err(Error::Invalid("relation would create a cycle"));
    }
    let collapsed: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM issue_dependencies b
         JOIN issue_roots d ON d.id=b.dependent JOIN issue_roots p ON p.id=b.prerequisite
         WHERE d.canonical=p.canonical)",
        [],
        |r| r.get(0),
    )?;
    if collapsed {
        return Err(Error::Invalid(
            "a blocker resolves to its own canonical issue",
        ));
    }
    Ok(())
}

fn verify_hierarchy(db: &Connection) -> anyhow::Result<()> {
    let valid: bool = db.query_row(
        "WITH history AS (
           SELECT h.*,lag(new_parent) OVER(PARTITION BY child ORDER BY sequence) AS previous,
             row_number() OVER(PARTITION BY child ORDER BY sequence DESC) AS newest
           FROM issue_parent_history h
         )
         SELECT NOT EXISTS (
           SELECT 1 FROM history h LEFT JOIN activity a USING(sequence)
           LEFT JOIN issues c ON c.id=h.child LEFT JOIN issues p ON p.id=h.new_parent
           LEFT JOIN issue_parents live ON live.child=h.child
           LEFT JOIN external_issue_graph_audit g USING(sequence)
           WHERE a.issue_id IS NOT h.child OR c.id IS NULL OR h.old_parent IS NOT h.previous
             OR a.issue_version NOT BETWEEN 1 AND c.version
             OR (a.kind='parent_changed' AND a.issue_version<=1)
             OR (h.new_parent IS NOT NULL AND p.project_id IS NOT c.project_id)
             OR (h.newest=1 AND live.parent IS NOT h.new_parent)
             OR (a.kind NOT IN ('issue_created','issue_proposed','parent_changed'))
             OR (a.kind<>'parent_changed' AND h.old_parent IS NOT NULL)
             OR (g.sequence IS NOT NULL AND (g.old_target IS NOT h.old_parent OR g.new_target IS NOT h.new_parent))
             OR EXISTS(SELECT 1 FROM issues peer WHERE peer.id IN (h.old_parent,h.new_parent)
               AND NOT EXISTS(SELECT 1 FROM activity_related r WHERE r.sequence=h.sequence
                 AND r.issue_id=peer.id AND (r.kind='parent_changed' OR
                   (a.kind<>'parent_changed' AND r.kind IN ('blocking_relations_added','duplicate_changed')))))
         ) AND NOT EXISTS (
           SELECT 1 FROM activity_related r LEFT JOIN history h USING(sequence)
           WHERE r.kind='parent_changed' AND
             (h.child IS NULL OR (r.issue_id IS NOT h.old_parent AND r.issue_id IS NOT h.new_parent))
         ) AND NOT EXISTS (
           SELECT 1 FROM issue_parents p WHERE NOT EXISTS(SELECT 1 FROM history h WHERE h.child=p.child)
         ) AND NOT EXISTS (
           SELECT 1 FROM activity a LEFT JOIN history h USING(sequence)
           WHERE a.kind='parent_changed' AND h.child IS NULL
         )",
        [],
        |r| r.get(0),
    )?;
    anyhow::ensure!(valid, "invalid issue parent history");
    validate(db)?;
    Ok(())
}

pub(super) fn birth_parent(tx: &Connection, issue: &str) -> Result<Option<String>> {
    Ok(tx
        .query_row(
            "SELECT h.new_parent FROM issue_parent_history h JOIN activity a USING(sequence)
             WHERE h.child=? AND a.kind IN ('issue_created','issue_proposed')",
            [issue],
            |r| r.get(0),
        )
        .optional()?)
}

fn stage_parent(tx: &Transaction<'_>, child: &str, parent: Option<&str>) -> Result<()> {
    if let Some(parent) = parent {
        if child == parent {
            return Err(Error::Invalid("an issue cannot parent itself"));
        }
        tx.execute("INSERT INTO issue_parents VALUES(?,?) ON CONFLICT(child) DO UPDATE SET parent=excluded.parent",params![child,parent])?;
    } else {
        tx.execute("DELETE FROM issue_parents WHERE child=?", [child])?;
    }
    validate(tx)
}

fn history(
    tx: &Transaction<'_>,
    sequence: i64,
    child: &str,
    old: Option<&str>,
    new: Option<&str>,
) -> Result<()> {
    tx.execute(
        "INSERT INTO issue_parent_history VALUES(?,?,?,?)",
        params![sequence, child, old, new],
    )?;
    Ok(())
}

pub(super) fn attach_at_birth(
    tx: &Transaction<'_>,
    sequence: i64,
    child: &str,
    parent: Option<&str>,
) -> Result<()> {
    if let Some(parent) = parent {
        stage_parent(tx, child, Some(parent))?;
        history(tx, sequence, child, None, Some(parent))?;
        if !projected(tx, sequence, parent)? {
            related(tx, sequence, parent, "parent_changed", None)?;
        }
        record_blocked_reservation(tx, parent, "server")?;
    }
    Ok(())
}

fn projected(tx: &Transaction<'_>, sequence: i64, id: &str) -> Result<bool> {
    Ok(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM activity_related WHERE sequence=? AND issue_id=?)",
        params![sequence, id],
        |r| r.get(0),
    )?)
}

fn descendants(tx: &Transaction<'_>, root: &str) -> Result<Vec<String>> {
    Ok(tx
        .prepare(
            "WITH RECURSIVE subtree(id) AS (SELECT child FROM issue_parents WHERE parent=? UNION
 SELECT p.child FROM subtree s JOIN issue_parents p ON p.parent=s.id)
 SELECT id FROM subtree ORDER BY id",
        )?
        .query_map([root], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

pub(super) fn inherited_changed(tx: &Transaction<'_>, sequence: i64, root: &str) -> Result<()> {
    for id in descendants(tx, root)? {
        if !projected(tx, sequence, &id)? {
            related(tx, sequence, &id, "blocker_resolution_changed", None)?;
        }
        record_blocked_reservation(tx, &id, "server")?;
    }
    Ok(())
}

fn insert(tx: &Transaction<'_>, dependent: &str, prerequisite: &str) -> Result<usize> {
    if dependent == prerequisite {
        return Err(Error::Invalid("an issue cannot block itself"));
    }
    Ok(tx.execute(
        "INSERT INTO issue_blockers VALUES (?,?)
        ON CONFLICT(dependent, prerequisite) DO NOTHING",
        params![dependent, prerequisite],
    )?)
}

// Only unadmitted reservations can lose their claim. Existing executions retain ownership.
fn fence_unstarted(tx: &Transaction<'_>, issue: &str) -> Result<Option<String>> {
    Ok(tx.query_row(
        "UPDATE runs SET recovery=CASE WHEN (SELECT duplicate_of FROM issues WHERE id=?1) IS NULL
            THEN 'blocked_before_start' ELSE 'duplicate_before_start' END
         WHERE issue_id=?1 AND execution_id IS NULL AND finish IS NULL AND recovery IS NULL
         AND ((SELECT duplicate_of FROM issues WHERE id=?1) IS NOT NULL
              OR EXISTS(SELECT 1 FROM direct_blockers WHERE dependent=?1 AND NOT complete AND NOT withdrawn))
         RETURNING id",
        [issue], |r| r.get(0),
    ).optional()?)
}

pub(super) fn record_blocked_reservation(
    tx: &Transaction<'_>,
    issue: &str,
    actor: &str,
) -> Result<()> {
    if let Some(run) = fence_unstarted(tx, issue)? {
        event(tx, "run_blocked_before_start", actor, issue, Some(&run))?;
        record_settlement(tx, &run, tx.last_insert_rowid())?;
    }
    Ok(())
}

pub(super) fn related(
    tx: &Transaction<'_>,
    sequence: i64,
    issue: &str,
    kind: &str,
    run: Option<&str>,
) -> Result<()> {
    tx.execute("UPDATE issues SET version=version+1 WHERE id=?", [issue])?;
    tx.execute(
        "INSERT INTO activity_related(sequence,issue_id,kind,workflow_state,issue_version,run_id)
        SELECT ?,id,?,workflow_state,version,? FROM issues WHERE id=?",
        params![sequence, kind, run, issue],
    )?;
    Ok(())
}

// All declared prerequisites in this subtree resolve through the edited issue.
const DEPENDENT_FAMILY: &str = "WITH RECURSIVE family(id) AS (
    VALUES(?1) UNION ALL SELECT i.id FROM issues i JOIN family ON i.duplicate_of=family.id
), affected(id) AS (
    SELECT DISTINCT b.dependent FROM family JOIN issue_dependencies b ON b.prerequisite=family.id
)";

fn dependents(tx: &Transaction<'_>, issue: &str) -> Result<Vec<String>> {
    let mut stmt = tx.prepare(&format!(
        "{DEPENDENT_FAMILY} SELECT affected.id FROM affected JOIN issues i USING(id)
         JOIN projects p ON p.id=i.project_id WHERE NOT p.archived"
    ))?;
    Ok(stmt
        .query_map([issue], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

pub(super) fn refresh_unarchived(tx: &Transaction<'_>, project: &str, sequence: i64) -> Result<()> {
    // Without an archived snapshot, every foreign prerequisite can have changed.
    // Fence an old observation once per dependent when the project reopens.
    let issues: Vec<String> = tx
        .prepare(
            "SELECT i.id FROM issues i WHERE i.project_id=? AND EXISTS(
             SELECT 1 FROM issue_dependencies b JOIN issues p ON p.id=b.prerequisite
             WHERE b.dependent=i.id AND p.project_id<>i.project_id
         ) ORDER BY i.number",
        )?
        .query_map([project], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for issue in issues {
        related(tx, sequence, &issue, "project_unarchived", None)?;
    }
    Ok(())
}

pub(super) fn completed(tx: &Transaction<'_>, sequence: i64, prerequisite: &str) -> Result<()> {
    if canonical(tx, prerequisite)? == prerequisite {
        for id in dependents(tx, prerequisite)? {
            related(tx, sequence, &id, "blocker_completed", None)?;
        }
    }
    Ok(())
}

pub(super) fn reopened(
    tx: &Transaction<'_>,
    sequence: i64,
    before: BTreeMap<String, Vec<Blocker>>,
) -> Result<()> {
    for (dependent, previous) in before {
        let current = direct(tx, &dependent)?;
        if current != previous {
            let mut run = None;
            if current.iter().any(Blocker::holds) && !previous.iter().any(Blocker::holds) {
                run = fence_unstarted(tx, &dependent)?;
            }
            related(tx, sequence, &dependent, "blocker_reopened", run.as_deref())?;
            if let Some(run) = run {
                record_settlement(tx, &run, sequence)?;
            }
        }
    }
    Ok(())
}

pub(super) fn affected_rows(
    tx: &Transaction<'_>,
    issue: &str,
) -> Result<BTreeMap<String, Vec<Blocker>>> {
    dependents(tx, issue)?
        .into_iter()
        .map(|id| {
            let rows = direct(tx, &id)?;
            Ok((id, rows))
        })
        .collect()
}

fn canonical(tx: &Transaction<'_>, issue: &str) -> Result<String> {
    Ok(tx.query_row(
        "SELECT canonical FROM issue_roots WHERE id=?",
        [issue],
        |r| r.get(0),
    )?)
}

struct BlockerAuthor<'a> {
    run: &'a str,
    issue: &'a str,
    claim: Option<&'a str>,
}

fn edit_blocker(
    tx: &Transaction<'_>,
    dependent: &str,
    prerequisite: &str,
    add: bool,
    author: Option<BlockerAuthor<'_>>,
    editor: Option<&project_graph::Editor>,
    now: i64,
) -> Result<bool> {
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM issue_blockers WHERE dependent=? AND prerequisite=?)",
        params![dependent, prerequisite],
        |row| row.get(0),
    )?;
    if exists == add {
        return Ok(false);
    }
    project_archive::allow_issue_write(tx, dependent)?;
    project_archive::allow_issue_write(tx, prerequisite)?;
    let changed = if add {
        insert(tx, dependent, prerequisite)?
    } else {
        tx.execute(
            "DELETE FROM issue_blockers WHERE dependent=? AND prerequisite=?",
            params![dependent, prerequisite],
        )?
    };
    if changed == 0 {
        return Ok(false);
    }
    if add {
        validate(tx)?;
    }
    // The run-authorized path already sweeps deadlines in agent_transaction.
    let expired = add && author.is_none() && recovery::expire(tx, now)?;
    let kind = if add { ADDED } else { REMOVED };
    let run = author.as_ref().map(|author| author.run);
    let actor = run
        .or_else(|| editor.map(project_graph::Editor::actor))
        .ok_or(Error::InvalidActivity)?;
    tx.execute(
        "UPDATE issues SET version=version+1 WHERE id=?",
        [dependent],
    )?;
    event(tx, kind, actor, dependent, run)?;
    let sequence = tx.last_insert_rowid();
    if let Some(claim) = author.as_ref().and_then(|author| author.claim) {
        tx.execute(
            "UPDATE activity SET claim_id=? WHERE sequence=?",
            params![claim, sequence],
        )?;
    }
    let related_run = author
        .as_ref()
        .filter(|author| author.issue == prerequisite)
        .map(|author| author.run);
    related(tx, sequence, prerequisite, kind, related_run)?;
    if let Some(editor) = editor {
        editor.record(tx, sequence, project_graph::Operands::Blocker(prerequisite))?;
    }
    inherited_changed(tx, sequence, dependent)?;
    if add {
        let actor = if author.is_some() || editor.is_some_and(project_graph::Editor::delegated) {
            "server"
        } else {
            actor
        };
        record_blocked_reservation(tx, dependent, actor)?;
    }
    Ok(expired)
}

pub(super) fn insert_create_blockers(
    tx: &Transaction<'_>,
    project: &str,
    issue: &str,
    blocked_by: &std::collections::BTreeSet<Uuid>,
    blocks: &std::collections::BTreeSet<Uuid>,
) -> Result<()> {
    for prerequisite in blocked_by {
        let peer = prerequisite.to_string();
        issues::require_project_issue(tx, project, &peer)?;
        insert(tx, issue, &peer)?;
    }
    for dependent in blocks {
        let peer = dependent.to_string();
        issues::require_project_issue(tx, project, &peer)?;
        insert(tx, &peer, issue)?;
    }
    if !blocked_by.is_empty() || !blocks.is_empty() {
        validate(tx)?;
    }
    Ok(())
}

enum IssueCreator {
    Direct(String),
    External {
        actor: String,
        identity: Uuid,
        credential: Uuid,
        grant: Uuid,
    },
}

impl IssueCreator {
    fn event_actor(&self) -> &str {
        match self {
            Self::Direct(user) => user,
            Self::External { actor, .. } => actor,
        }
    }

    fn direct_user(&self) -> Option<&str> {
        match self {
            Self::Direct(user) => Some(user),
            Self::External { .. } => None,
        }
    }

    fn integration(&self) -> Option<String> {
        match self {
            Self::Direct(_) => None,
            Self::External { identity, .. } => Some(identity.to_string()),
        }
    }
}

impl Store {
    #[cfg(test)]
    pub(crate) fn create(
        &mut self,
        key: &str,
        selected: Option<&str>,
        request: CreateIssue<String>,
    ) -> Result<Created> {
        self.create_authorized(key, selected, request)
    }

    pub(crate) fn create_with_workflow_selector(
        &mut self,
        key: &str,
        selected: Option<&str>,
        request: CreateIssue<String, String>,
    ) -> Result<Created> {
        self.create_authorized(key, selected, request)
    }

    fn create_authorized<W: ToString>(
        &mut self,
        key: &str,
        selected: Option<&str>,
        request: CreateIssue<String, W>,
    ) -> Result<Created> {
        let project = selected.unwrap_or(agent_work::PROJECT);
        self.create_resolving(
            project,
            request,
            |tx, keys| match execution_access::direct_principal(tx, keys, key) {
                Ok(principal) => Ok(IssueCreator::Direct(principal.id().into())),
                Err(Error::Unauthorized) if selected.is_some() => {
                    let principal = integration_keys::authorize(
                        tx,
                        keys,
                        integration_keys::Proof::Bearer(key),
                    )?;
                    let scope = external_project_grants::project_grant_for(tx, principal, project)?
                        .filter(|scope| {
                            scope
                                .grant
                                .capabilities
                                .contains(&crate::integration_grant::Capability::CreateIssue)
                        })
                        .ok_or(Error::Unauthorized)?;
                    let name = integration_keys::actor_name(tx, principal.integration)?;
                    Ok(IssueCreator::External {
                        actor: format!("external:{name}"),
                        identity: principal.integration,
                        credential: principal.credential,
                        grant: scope.grant.grant_id,
                    })
                }
                Err(error) => Err(error),
            },
            |tx, reference| issues::resolve_scoped_issue(tx, project, &reference),
            |tx, keys| {
                use instance_configuration::{Authorization, Permission};
                Authorization::check(tx, keys, key, Permission::ReadWorkflows)?;
                Ok(())
            },
        )
    }

    #[cfg(test)]
    pub(crate) fn create_with_references(
        &mut self,
        project: &str,
        request: CreateIssue<String>,
        actor: &str,
    ) -> Result<Created> {
        self.create_resolving(
            project,
            request,
            |_, _| Ok(IssueCreator::Direct(actor.into())),
            |tx, reference| issues::resolve_scoped_issue(tx, project, &reference),
            |_, _| Ok(()),
        )
    }

    #[cfg(test)]
    pub(crate) fn create_in_project(
        &mut self,
        project: &str,
        request: CreateIssue,
    ) -> Result<Created> {
        self.create_resolving(
            project,
            request,
            |_, _| Ok(IssueCreator::Direct("user".into())),
            |_, id| Ok(id),
            |_, _| Ok(()),
        )
    }

    fn create_resolving<T: Ord, W: ToString>(
        &mut self,
        project: &str,
        request: CreateIssue<T, W>,
        authorize: impl FnOnce(&Transaction<'_>, &Keys) -> Result<IssueCreator>,
        resolve: impl Fn(&Transaction<'_>, T) -> Result<Uuid>,
        authorize_names: impl FnOnce(&Transaction<'_>, &Keys) -> Result<()>,
    ) -> Result<Created> {
        let tx = self.db.transaction()?;
        let creator = authorize(&tx, &self.keys)?;
        if !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM projects WHERE id=?)",
            [project],
            |r| r.get::<_, bool>(0),
        )? {
            return Err(Error::Missing);
        }
        validate_title(&request.title)?;
        validate_description(request.description.as_deref())?;
        let actor = creator.event_actor();
        let direct_user = creator.direct_user();
        let integration = creator.integration();
        let selector = request.workflow_id.as_ref().map(ToString::to_string);
        let name = selector
            .as_deref()
            .map(definitions::selector_name)
            .transpose()?
            .flatten();
        if name.is_some() {
            authorize_names(&tx, &self.keys)?;
        }
        let existing = tx
            .query_row(
                "SELECT id,create_task,create_description,initial_links,create_actor,create_integration
                 FROM issues WHERE project_id=? AND request_id=?",
                params![project, request.request_id.to_string()],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, String>(3)?, r.get::<_, Option<String>>(4)?, r.get::<_, Option<String>>(5)?)),
            )
            .optional()?;
        const REPLAY_CONFLICT: Error =
            Error::Conflict("request ID already used for a different create");
        if let Some((_, title, description, _, user, external)) = &existing
            && ((user.as_deref(), external.as_deref()) != (direct_user, integration.as_deref())
                || title != &request.title
                || description != &request.description)
        {
            return Err(REPLAY_CONFLICT);
        }
        let workflow_id = match (selector.as_deref(), name, &existing) {
            // The creation event pins the original definition. Use its immutable name
            // when retrying instead of resolving a possibly reassigned current name.
            (Some(_), Some(name), Some((id, ..))) => {
                let original: Option<String> = tx
                    .query_row(
                        "SELECT d.workflow_id FROM activity a
                         JOIN workflow_definitions d ON d.revision=a.definition_revision
                         WHERE a.issue_id=?1 AND a.kind='issue_created' AND d.name=?2 COLLATE BINARY",
                        params![id, name],
                        |r| r.get(0),
                    )
                    .optional()?;
                Some(parse_id(&original.ok_or(REPLAY_CONFLICT)?)?)
            }
            (Some(selector), _, _) => Some(definitions::resolve_workflow_selector(&tx, selector)?),
            (None, _, _) => None,
        };
        let request = CreateIssue {
            workflow_id,
            request_id: request.request_id,
            title: request.title,
            description: request.description,
            blocked_by: request
                .blocked_by
                .into_iter()
                .map(|item| resolve(&tx, item))
                .collect::<Result<_>>()?,
            blocks: request
                .blocks
                .into_iter()
                .map(|item| resolve(&tx, item))
                .collect::<Result<_>>()?,
            parent: request.parent.map(|x| resolve(&tx, x)).transpose()?,
            duplicate_of: request
                .duplicate_of
                .map(|item| resolve(&tx, item))
                .transpose()?,
        };
        // Persist the requested selector, not the resolved project default or head.
        // An exact retry returns the receipt even after either one changes.
        let (blocked_by, blocks, duplicate_of) =
            (&request.blocked_by, &request.blocks, request.duplicate_of);
        let intention = match request.workflow_id {
            Some(workflow) => serde_json::to_string(&(blocked_by, blocks, duplicate_of, workflow))?,
            None => serde_json::to_string(&(blocked_by, blocks, duplicate_of))?,
        };
        let parent = request.parent.map(|id| id.to_string());
        if let Some((id, _, _, links, _, _)) = existing {
            if intention != links || birth_parent(&tx, &id)? != parent {
                return Err(REPLAY_CONFLICT);
            }
            return Ok(Created {
                issue_id: parse_id(&id)?,
            });
        }
        project_archive::allow_write(&tx, project)?;
        let (workflow, initial): (String, String) = tx
            .query_row(
                "SELECT h.id,d.initial FROM projects p
                 JOIN active_workflow_heads h ON h.id=COALESCE(?2,p.default_workflow_id)
                 JOIN workflow_definitions d ON d.revision=h.revision
                 WHERE p.id=?1",
                params![project, request.workflow_id.map(|id| id.to_string())],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .ok_or(match request.workflow_id {
                Some(_) => Error::MissingWorkflow,
                None => Error::Invalid("project has no active default workflow"),
            })?;
        if let Some(id) = &parent {
            issues::require_project_issue(&tx, project, id)?;
        }
        let expired = (parent.is_some() || !request.blocks.is_empty())
            && recovery::expire(&tx, (self.clock)())?;
        let issue_id = Uuid::new_v4();
        let issue = issue_id.to_string();
        let duplicate = request.duplicate_of.map(|id| id.to_string());
        if let Some(target) = &duplicate {
            issues::require_project_issue(&tx, project, target)?;
        }
        let number = issues::next_issue_number(&tx, project)?;
        tx.execute(
            "INSERT INTO issues(project_id,number,id,request_id,task,description,initial_links,duplicate_of,workflow_id,workflow_state,create_task,create_description,create_actor,create_integration)
             VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            params![
                project, number, issue,
                request.request_id.to_string(),
                request.title, request.description,
                intention,
                duplicate, workflow, initial, request.title, request.description, direct_user, integration
            ],
        )?;
        execution_access::initialize_issue(&tx, &issue, direct_user)?;
        insert_create_blockers(&tx, project, &issue, &request.blocked_by, &request.blocks)?;
        event(&tx, "issue_created", actor, &issue, None)?;
        let sequence = tx.last_insert_rowid();
        if let IssueCreator::External {
            credential, grant, ..
        } = &creator
        {
            tx.execute(
                "INSERT INTO external_issue_create_audit(sequence,issue_id,credential_id,grant_id)
                 VALUES(?,?,?,?)",
                params![sequence, issue, credential.to_string(), grant.to_string()],
            )?;
        }
        for peer_id in request.blocked_by.union(&request.blocks) {
            let peer = peer_id.to_string();
            let run = if duplicate.is_some() && request.blocks.contains(peer_id) {
                fence_unstarted(&tx, &peer)?
            } else {
                None
            };
            related(&tx, sequence, &peer, ADDED, run.as_deref())?;
            if let Some(run) = run {
                record_settlement(&tx, &run, sequence)?;
            }
        }
        if let Some(target) = duplicate {
            related(&tx, sequence, &target, "duplicate_changed", None)?;
        }
        attach_at_birth(&tx, sequence, &issue, parent.as_deref())?;
        for peer in &request.blocks {
            inherited_changed(&tx, sequence, &peer.to_string())?;
        }
        if request.duplicate_of.is_none() {
            for peer in request.blocks {
                record_blocked_reservation(&tx, &peer.to_string(), actor)?;
            }
        }
        tx.commit()?;
        self.dispatch_changed |= expired;
        Ok(Created { issue_id })
    }

    #[cfg(test)]
    pub fn set_blocker(
        &mut self,
        user: &str,
        dependent: Uuid,
        prerequisite: Uuid,
        add: bool,
    ) -> Result<()> {
        self.set_blocker_resolving(user, add, |_| Ok((dependent, prerequisite)))
    }

    pub(crate) fn set_blocker_references(
        &mut self,
        user: &str,
        dependent: (&str, Option<&str>),
        prerequisite: (&str, Option<&str>),
        add: bool,
    ) -> Result<()> {
        let resolve = |tx: &Transaction<'_>, (reference, project)| match project {
            Some(project) => issues::resolve_scoped_issue(tx, project, reference),
            None => Uuid::parse_str(reference)
                .map_err(|_| Error::Invalid("numbered blocker operands require a project ID")),
        };
        self.set_blocker_resolving(user, add, |tx| {
            Ok((resolve(tx, dependent)?, resolve(tx, prerequisite)?))
        })
    }

    fn set_blocker_resolving(
        &mut self,
        user: &str,
        add: bool,
        resolve: impl FnOnce(&Transaction<'_>) -> Result<(Uuid, Uuid)>,
    ) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let actor = project_graph::Editor::authorize(
            &tx,
            &self.keys,
            user,
            crate::integration_grant::Capability::EditIssueRelations,
        )?;
        let (dependent, prerequisite) = resolve(&tx).map_err(|e| actor.conceal_missing(e))?;
        // Authorize both direct operands, including no-op replays, without
        // treating any canonical root or affected dependent as an operand.
        let dependent = dependent.to_string();
        let prerequisite = prerequisite.to_string();
        let project = actor.issue_project(&tx, &dependent)?;
        let peer = actor.issue_project(&tx, &prerequisite)?;
        if project != peer && actor.requires_route() {
            return Err(Error::Unauthorized);
        }
        actor.require_edges(&tx, &project, &dependent, [prerequisite.as_str()])?;
        let expired = edit_blocker(
            &tx,
            &dependent,
            &prerequisite,
            add,
            None,
            Some(&actor),
            (self.clock)(),
        )?;
        tx.commit()?;
        self.dispatch_changed |= expired;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn set_agent_blocker(
        &mut self,
        authority: (Uuid, Uuid),
        key: &str,
        endpoints: (Uuid, Uuid),
        add: bool,
    ) -> Result<()> {
        self.set_agent_blocker_resolving(authority, key, add, |_, _| Ok(endpoints))
    }

    pub(crate) fn set_agent_blocker_references(
        &mut self,
        authority: (Uuid, Uuid),
        key: &str,
        dependent: (&str, Option<&str>),
        prerequisite: (&str, Option<&str>),
        add: bool,
    ) -> Result<()> {
        self.set_agent_blocker_resolving(authority, key, add, |tx, project| {
            let resolve = |(reference, selected): (&str, Option<&str>)| {
                if selected
                    .is_some_and(|selected| selected != project && selected != AUTO_PROJECT_ID)
                {
                    return Err(Error::Missing);
                }
                match Uuid::parse_str(reference) {
                    Ok(id) => Ok(id),
                    Err(_) => issues::resolve_scoped_issue(tx, project, reference),
                }
            };
            Ok((resolve(dependent)?, resolve(prerequisite)?))
        })
    }

    fn set_agent_blocker_resolving(
        &mut self,
        (run, execution): (Uuid, Uuid),
        key: &str,
        add: bool,
        resolve: impl FnOnce(&Transaction<'_>, &str) -> Result<(Uuid, Uuid)>,
    ) -> Result<()> {
        let now = (self.clock)();
        self.agent_transaction(run, key, execution, |tx, run| {
            let (project, _) = agents::agent_scope(tx, run)?;
            let (dependent, prerequisite) = resolve(tx, &project)?;
            let dependent = dependent.to_string();
            let prerequisite = prerequisite.to_string();
            // Prefer the dependent's claim so attribution is stable if both are live.
            let (issue, claim) = match agents::live_claim_for_issue(tx, run, &dependent) {
                Ok(claim) => (dependent.as_str(), claim),
                Err(Error::Unauthorized) => (
                    prerequisite.as_str(),
                    agents::live_claim_for_issue(tx, run, &prerequisite)?,
                ),
                Err(error) => return Err(error),
            };
            restore::allow_work(tx)?;
            issues::require_project_issue(tx, &project, &dependent)?;
            issues::require_project_issue(tx, &project, &prerequisite)?;
            edit_blocker(
                tx,
                &dependent,
                &prerequisite,
                add,
                Some(BlockerAuthor {
                    run,
                    issue,
                    claim: Some(&claim),
                }),
                None,
                now,
            )?;
            Ok(())
        })
    }

    #[cfg(test)]
    pub fn change_duplicate(
        &mut self,
        user: &str,
        requested_project: Option<&str>,
        id: Uuid,
        edit: ChangeDuplicate,
    ) -> Result<()> {
        self.change_relation_resolving(user, requested_project, RelationKind::Duplicate, |_, _| {
            Ok((id, edit))
        })
    }

    pub(crate) fn change_relation_references(
        &mut self,
        user: &str,
        requested_project: Option<&str>,
        reference: &str,
        kind: RelationKind,
        edit: ChangeRelation<String>,
    ) -> Result<()> {
        self.change_relation_resolving(user, requested_project, kind, |tx, project| {
            let resolve = |reference: &str| match requested_project {
                Some(_) => issues::resolve_project_path_issue(tx, project, reference),
                None => Uuid::parse_str(reference)
                    .map_err(|_| Error::Invalid("numbered relation operands require a project ID")),
            };
            Ok((
                resolve(reference)?,
                edit.try_map(|reference| resolve(&reference))?,
            ))
        })
    }

    fn change_relation_resolving(
        &mut self,
        user: &str,
        requested_project: Option<&str>,
        kind: RelationKind,
        resolve: impl FnOnce(&Transaction<'_>, &str) -> Result<(Uuid, ChangeRelation)>,
    ) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let actor = project_graph::Editor::authorize(
            &tx,
            &self.keys,
            user,
            crate::integration_grant::Capability::EditIssueRelations,
        )?;
        let project = actor.require_project(&tx, requested_project)?;
        let (id, edit) = resolve(&tx, project).map_err(|e| actor.conceal_missing(e))?;
        let expired = edit_relation(
            &tx,
            project,
            id,
            (kind, edit),
            None,
            Some(&actor),
            (self.clock)(),
        )
        .map_err(|e| actor.conceal_missing(e))?;
        tx.commit()?;
        self.dispatch_changed |= expired;
        Ok(())
    }

    pub(crate) fn change_agent_relation_references(
        &mut self,
        key: &str,
        (run, execution): (Uuid, Uuid),
        selected: Option<&str>,
        reference: &str,
        kind: RelationKind,
        edit: ChangeRelation<String>,
    ) -> Result<()> {
        let now = (self.clock)();
        self.agent_transaction(run, key, execution, |tx, run| {
            restore::allow_work(tx)?;
            let (project, _) = agents::agent_scope(tx, run)?;
            if selected.is_some_and(|selected| selected != project && selected != AUTO_PROJECT_ID) {
                return Err(Error::Missing);
            }
            let uuid = |reference: &str| {
                Uuid::parse_str(reference)
                    .map_err(|_| Error::Invalid("numbered relation operands require a project ID"))
            };
            let (id, edit) = match selected {
                Some(_) => (
                    issues::resolve_project_path_issue(tx, &project, reference)?,
                    edit.try_map(|reference| {
                        issues::resolve_scoped_issue(tx, &project, &reference)
                    })?,
                ),
                None => (
                    uuid(reference)?,
                    edit.try_map(|reference| uuid(&reference))?,
                ),
            };
            edit_relation(tx, &project, id, (kind, edit), Some(run), None, now)?;
            Ok(())
        })
    }
}

fn edit_relation(
    tx: &Transaction<'_>,
    project: &str,
    id: Uuid,
    (kind, edit): (RelationKind, ChangeRelation),
    author: Option<&str>,
    editor: Option<&project_graph::Editor>,
    now: i64,
) -> Result<bool> {
    let (expected, target) = match edit {
        ChangeRelation::Add { target } => (None, Some(target)),
        ChangeRelation::Move { from, to } => (Some(from), Some(to)),
        ChangeRelation::Remove { target } => (Some(target), None),
    };
    let source = id.to_string();
    let expected = expected.map(|id| id.to_string());
    let target = target.map(|id| id.to_string());
    let endpoints = || {
        std::iter::once(&source)
            .chain(expected.iter())
            .chain(target.iter())
    };
    for endpoint in endpoints() {
        issues::require_project_issue(tx, project, endpoint)?;
    }
    if let Some(editor) = editor {
        editor.require_edges(
            tx,
            project,
            &source,
            expected.iter().chain(&target).map(String::as_str),
        )?;
    }
    let witness = author
        .map(|run| relation_claim(tx, run, &source, expected.as_deref(), target.as_deref()))
        .transpose()?;
    let parent = kind == RelationKind::Parent;
    let current: Option<String> = tx
        .query_row(
            if parent {
                "SELECT (SELECT parent FROM issue_parents WHERE child=?)"
            } else {
                "SELECT duplicate_of FROM issues WHERE id=?"
            },
            [&source],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(Error::Missing)?;
    if current == target || (target.is_none() && current != expected) {
        return Ok(false);
    }
    if current != expected {
        return Err(Error::Conflict(if parent {
            "parent changed; inspect the issue"
        } else {
            "duplicate target changed; inspect the issue"
        }));
    }
    for endpoint in endpoints() {
        project_archive::allow_issue_write(tx, endpoint)?;
    }
    if !parent && target.as_ref() == Some(&source) {
        return Err(Error::Invalid("an issue cannot duplicate itself"));
    }
    let expired = author.is_none() && recovery::expire(tx, now)?;
    let mut changes = BTreeMap::new();
    let event_kind = if parent {
        "parent_changed"
    } else {
        "duplicate_changed"
    };
    if parent {
        let before = descendants(tx, &source)?
            .into_iter()
            .map(|id| Ok((direct(tx, &id)?, id)))
            .collect::<Result<Vec<_>>>()?;
        stage_parent(tx, &source, target.as_deref())?;
        tx.execute("UPDATE issues SET version=version+1 WHERE id=?", [&source])?;
        for (rows, id) in before {
            if direct(tx, &id)? != rows {
                changes.insert(id, "blocker_resolution_changed");
            }
        }
    } else {
        let before = affected_rows(tx, &source)?;
        tx.execute(
            "UPDATE issues SET duplicate_of=?,version=version+1 WHERE id=?",
            params![target, source],
        )?;
        validate(tx)?;
        for (dependent, rows) in before {
            if direct(tx, &dependent)? != rows {
                changes.insert(dependent, "blocker_resolution_changed");
            }
        }
    }
    for peer in current.into_iter().chain(target.iter().cloned()) {
        changes.insert(peer, event_kind);
    }
    let reservation = if !parent && author.is_none() {
        fence_unstarted(tx, &source)?
    } else {
        None
    };
    let actor = author
        .or_else(|| editor.map(project_graph::Editor::actor))
        .ok_or(Error::InvalidActivity)?;
    event(
        tx,
        event_kind,
        actor,
        &source,
        author.or(reservation.as_deref()),
    )?;
    let sequence = tx.last_insert_rowid();
    if parent {
        history(
            tx,
            sequence,
            &source,
            expected.as_deref(),
            target.as_deref(),
        )?;
    }
    if let Some((_, claim)) = &witness {
        tx.execute(
            "UPDATE activity SET claim_id=? WHERE sequence=?",
            params![claim, sequence],
        )?;
    }
    if let Some(editor) = editor {
        editor.record(
            tx,
            sequence,
            project_graph::Operands::Target {
                old: expected.as_deref(),
                new: target.as_deref(),
            },
        )?;
    }
    if let Some(run) = reservation {
        record_settlement(tx, &run, sequence)?;
    }
    for (peer, kind) in &changes {
        let reservation = if !parent && author.is_none() {
            fence_unstarted(tx, peer)?
        } else {
            None
        };
        let attributed =
            author.filter(|_| witness.as_ref().is_some_and(|(issue, _)| *issue == peer));
        related(
            tx,
            sequence,
            peer,
            kind,
            attributed.or(reservation.as_deref()),
        )?;
        if let Some(run) = reservation {
            record_settlement(tx, &run, sequence)?;
        }
    }
    if parent || author.is_some() {
        for id in changes.keys().chain(std::iter::once(&source)) {
            record_blocked_reservation(tx, id, "server")?;
        }
    }
    Ok(expired)
}

// Prefer the source claim. When both targets are required, attribute the edit
// to the claim on the target of the removed edge.
fn relation_claim<'a>(
    tx: &Transaction<'_>,
    run: &str,
    source: &'a str,
    from: Option<&'a str>,
    to: Option<&'a str>,
) -> Result<(&'a str, String)> {
    match agents::live_claim_for_issue(tx, run, source) {
        Ok(claim) => return Ok((source, claim)),
        Err(Error::Unauthorized) => {}
        Err(error) => return Err(error),
    }
    let endpoint = from.or(to).ok_or(Error::Unauthorized)?;
    let claim = agents::live_claim_for_issue(tx, run, endpoint)?;
    if let (Some(_), Some(target)) = (from, to) {
        agents::live_claim_for_issue(tx, run, target)?;
    }
    Ok((endpoint, claim))
}

#[cfg(test)]
mod tests {
    use super::super::recovery_tests::{Fixture, issue};
    use super::*;

    #[test]
    fn relation_writes_use_the_owner_or_live_claim_project() -> anyhow::Result<()> {
        const USER: &str = "test-user";
        const SIBLING: &str = "sibling";

        let fixture = Fixture::new();
        let mut store = fixture.open();
        let local = issue(&mut store);
        let local_peer = issue(&mut store);
        let workflow = definitions::STARTER_WORKFLOW.to_string();
        store.db.execute(
            "INSERT INTO projects(id,name,default_workflow_id) VALUES(?1,?1,?2)",
            params![SIBLING, workflow],
        )?;
        let mut sibling_issue = || {
            store
                .create_in_project(
                    SIBLING,
                    CreateIssue {
                        workflow_id: None,
                        request_id: Uuid::new_v4(),
                        title: "Sibling fixture".into(),
                        description: None,
                        blocked_by: Default::default(),
                        blocks: Default::default(),
                        parent: None,
                        duplicate_of: None,
                    },
                )
                .map(|created| created.issue_id)
        };
        let claimed = sibling_issue()?;
        let sibling_peer = sibling_issue()?;
        store.change_duplicate(
            USER,
            None,
            local,
            ChangeDuplicate::Add { target: local_peer },
        )?;

        let run =
            recovery_tests::register_fixture_sibling(&fixture, &mut store, SIBLING, &workflow)?;
        let key = store.keys.issue(run);
        let execution = Uuid::new_v4();
        store.admit_agent(run, &key, execution, |_| Ok(()))?;
        let claim = store.claim_issue(
            run,
            &key,
            execution,
            agents::ClaimRequest {
                issue: claimed,
                request: Uuid::new_v4(),
                version: 1,
            },
            |_, _| Ok(None),
        )?;
        let authority = (run, execution);
        let snapshot = |store: &Store| -> Result<String> {
            Ok(store.db.query_row(
                "SELECT json_array(
                    (SELECT json_group_array(json_array(id,version,state_entry_version,duplicate_of, strikes))
                     FROM (SELECT * FROM issues ORDER BY id)),
                    (SELECT count(*) FROM issue_blockers),
                    (SELECT count(*) FROM activity),
                    (SELECT count(*) FROM activity_related),
                    (SELECT json_array(issue_id,run_id,state_entry,outcome) FROM claims WHERE id=?1),
                    (SELECT json_array(execution_id,owner_deadline,finish,recovery,stop_pending)
                     FROM runs WHERE id=?2))",
                params![claim.to_string(), run.to_string()],
                |row| row.get(0),
            )?)
        };
        let before = snapshot(&store)?;
        let missing =
            |result: Result<()>| assert!(matches!(result, Err(Error::Missing)), "{result:?}");
        for add in [true, false] {
            missing(store.set_blocker(USER, local, Uuid::nil(), add));
            missing(store.set_blocker(USER, Uuid::nil(), local, add));
        }
        missing(store.change_duplicate(
            USER,
            Some(SIBLING),
            local,
            ChangeDuplicate::Add {
                target: sibling_peer,
            },
        ));
        missing(store.change_duplicate(
            USER,
            Some(agent_work::PROJECT),
            local,
            ChangeDuplicate::Remove {
                target: sibling_peer,
            },
        ));
        for outside in [claimed, Uuid::nil()] {
            missing(store.change_duplicate(
                USER,
                None,
                outside,
                ChangeDuplicate::Add { target: local_peer },
            ));
            missing(store.change_duplicate(
                USER,
                None,
                local,
                ChangeDuplicate::Add { target: outside },
            ));
            missing(store.change_duplicate(
                USER,
                None,
                local,
                ChangeDuplicate::Move {
                    from: local_peer,
                    to: outside,
                },
            ));
            // Both would be no-ops if equality or absence were checked before scope.
            missing(store.change_duplicate(
                USER,
                None,
                local,
                ChangeDuplicate::Move {
                    from: outside,
                    to: local_peer,
                },
            ));
            missing(store.change_duplicate(
                USER,
                None,
                local,
                ChangeDuplicate::Remove { target: outside },
            ));
        }
        for outside in [local_peer, Uuid::nil()] {
            for add in [true, false] {
                missing(store.set_agent_blocker(authority, &key, (claimed, outside), add));
                missing(store.set_agent_blocker(authority, &key, (outside, claimed), add));
            }
        }
        assert_eq!(snapshot(&store)?, before);
        assert_eq!(
            store
                .claim_workflow(run, &key, execution, claim)?
                .view
                .issue_id,
            claimed
        );
        store.set_agent_blocker(authority, &key, (sibling_peer, claimed), true)?;
        assert_eq!(
            direct(&store.db, &sibling_peer.to_string())?[0].issue_id,
            claimed.to_string()
        );
        Ok(())
    }
}
