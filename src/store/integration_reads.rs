//! Bounded issue relationships for admitted runs and project-scoped integrations.
use super::*;
use crate::integration_grant::Capability;
use external_project_grants::GrantScope;

const RELATION_PAGE: usize = 32;

use shunt_api::issues::BlockerRef;
pub(crate) use shunt_api::issues::IntegrationIssueView;

#[derive(Clone, Copy)]
enum Relation {
    BlockedBy,
    Blocks,
    DuplicateOf,
}

#[derive(Clone, Copy)]
pub(super) enum PeerScope<'a> {
    Project(&'a str),
    Integration(&'a external_project_grants::GrantObservation),
}

fn visibility(scope: PeerScope<'_>) -> (&'static str, String) {
    match scope {
        PeerScope::Project(project) => ("i.project_id=?2", project.to_owned()),
        PeerScope::Integration(grant) if grant.scope == GrantScope::All => ("1", String::new()),
        PeerScope::Integration(grant) => (
            "EXISTS(SELECT 1 FROM external_project_grant_members
                    WHERE grant_id=?2 AND project_id=i.project_id)",
            grant.grant_id.to_string(),
        ),
    }
}

fn visible_peers(
    tx: &Transaction<'_>,
    scope: PeerScope<'_>,
    issue: &str,
    relation: Relation,
    limit: usize,
) -> Result<Vec<(String, String)>> {
    let peers = match relation {
        Relation::BlockedBy => "SELECT prerequisite AS peer FROM issue_blockers WHERE dependent=?1",
        Relation::Blocks => "SELECT dependent AS peer FROM issue_blockers WHERE prerequisite=?1",
        Relation::DuplicateOf => "SELECT duplicate_of AS peer FROM issues WHERE id=?1",
    };
    // Filter before limiting. Keep the indexed relation lookup on the outer
    // side of the join, so SQLite can stop after the last visible peer.
    let (predicate, binding) = visibility(scope);
    let sql = format!(
        "SELECT p.peer,i.project_id FROM ({peers}) p
         CROSS JOIN issues i ON i.id=p.peer
         WHERE {predicate} ORDER BY p.peer LIMIT ?3"
    );
    let mut stmt = tx.prepare_cached(&sql)?;
    let rows = stmt.query_map(params![issue, binding, limit], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn canonical_in_project(tx: &Transaction<'_>, issue: &str, project: &str) -> Result<String> {
    // Duplicate mutations require both endpoints in one project. Still verify
    // every link as we follow it: corrupt data must not expose a foreign root.
    // UNION also prevents a corrupted duplicate cycle from looping forever.
    tx.prepare_cached(
        "WITH RECURSIVE chain(id,next) AS (
            SELECT id,duplicate_of FROM issues WHERE id=?1 AND project_id=?2
            UNION
            SELECT i.id,i.duplicate_of FROM chain c
            JOIN issues i ON i.id=c.next AND i.project_id=?2
         )
         SELECT id FROM chain WHERE next IS NULL",
    )?
    .query_row(params![issue, project], |row| row.get(0))
    .optional()?
    .ok_or(Error::InvalidActivity)
}

#[derive(serde::Serialize, ts_rs::TS)]
pub(super) struct DirectRelations {
    parent: Option<String>,
    children: Vec<String>,
    children_truncated: bool,
    blockers: Vec<blockers::Blocker>,
    blockers_truncated: bool,
    blocked_by: Vec<BlockerRef>,
    blocked_by_truncated: bool,
    blocks: Vec<String>,
    blocks_truncated: bool,
}

pub(super) fn direct_relations(
    tx: &Transaction<'_>,
    scope: PeerScope<'_>,
    issue: &str,
) -> Result<DirectRelations> {
    let mut blockers = visible_peers(tx, scope, issue, Relation::BlockedBy, RELATION_PAGE + 1)?;
    let blocked_by_truncated = blockers.len() > RELATION_PAGE;
    blockers.truncate(RELATION_PAGE);
    let mut blocked_by = Vec::with_capacity(blockers.len());
    for (issue_id, peer_project) in blockers {
        let canonical_issue_id = canonical_in_project(tx, &issue_id, &peer_project)?;
        blocked_by.push(BlockerRef {
            issue_id,
            canonical_issue_id,
        });
    }
    let mut dependents = visible_peers(tx, scope, issue, Relation::Blocks, RELATION_PAGE + 1)?;
    let blocks_truncated = dependents.len() > RELATION_PAGE;
    dependents.truncate(RELATION_PAGE);
    let (parent, children, children_truncated) = blockers::family(tx, issue)?;
    let (predicate, binding) = visibility(scope);
    // Parent and origin share the subject project. Apply scope to the
    // declared prerequisite before limiting, then verify its alias chain.
    let mut blockers = tx
        .prepare(&format!(
            "SELECT b.prerequisite,b.canonical,b.complete,b.withdrawn,b.kind,b.origin,i.project_id
        FROM direct_blockers b JOIN issues i ON i.id=b.prerequisite
        JOIN issues origin ON origin.id=b.origin JOIN issues subject ON subject.id=b.dependent
        WHERE b.dependent=?1 AND origin.project_id=subject.project_id AND {predicate} ORDER BY b.prerequisite,b.kind,b.origin LIMIT ?3"
        ))?
        .query_map(params![issue, binding, RELATION_PAGE + 1], |r| {
            Ok((blockers::blocker_row(r)?, r.get::<_, String>(6)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let blockers_truncated = blockers.len() > RELATION_PAGE;
    blockers.truncate(RELATION_PAGE);
    let blockers = blockers
        .into_iter()
        .map(|(b, project)| {
            if canonical_in_project(tx, &b.issue_id, &project)? != b.canonical_issue_id {
                return Err(Error::InvalidActivity);
            }
            Ok(b)
        })
        .collect::<Result<_>>()?;
    Ok(DirectRelations {
        parent,
        children,
        children_truncated,
        blockers,
        blockers_truncated,
        blocked_by,
        blocked_by_truncated,
        blocks: dependents.into_iter().map(|(id, _)| id).collect(),
        blocks_truncated,
    })
}

/// A project read capability also permits grant-wide relation context.
/// Otherwise authorize just this issue against the current actionable route.
pub(super) fn read_issue(
    tx: &Transaction<'_>,
    keys: &Keys,
    key: &str,
    project: &str,
    reference: &str,
    capability: Capability,
) -> Result<(Uuid, Option<external_project_grants::GrantObservation>)> {
    let principal = integration_keys::authorize(tx, keys, integration_keys::Proof::Bearer(key))?;
    let grant = external_project_grants::project_grant_for(tx, principal, project)?
        .ok_or(Error::Unauthorized)?
        .grant;
    if grant.capabilities.contains(&capability) {
        return Ok((
            issues::resolve_project_path_issue(tx, project, reference)?,
            Some(grant),
        ));
    }
    let actor = integration_keys::actor_name(tx, principal.integration)?;
    let (id, _) =
        transitions::require_routed_issue(tx, project, reference, &actor, grant.grant_id)?;
    Ok((id, None))
}

impl Store {
    pub(crate) fn show_project_issue_for_integration(
        &self,
        key: &str,
        project: &str,
        reference: &str,
    ) -> Result<IntegrationIssueView> {
        let tx = self.db.unchecked_transaction()?;
        let (id, broad) = read_issue(
            &tx,
            &self.keys,
            key,
            project,
            reference,
            Capability::ReadIssues,
        )?;
        let issue = id.to_string();
        let scope = match &broad {
            Some(grant) => PeerScope::Integration(grant),
            None => PeerScope::Project(project),
        };
        let relations = direct_relations(&tx, scope, &issue)?;
        let mut detail = tx.query_row(
            concat!(
                "SELECT i.number,i.task,i.description,i.version,i.workflow_id,h.revision,
                    i.workflow_state,s.name,s.kind,i.state_entry_version,i.manually_parked,
                    (SELECT coalesce(p.decision,'pending') FROM proposals p WHERE p.child=i.id),",
                issues::issue_facts!(),
                "
             FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id
             ",
                issues::issue_names_join!(),
                " WHERE i.id=?1 AND i.project_id=?2"
            ),
            params![issue, project],
            |row| {
                Ok(IntegrationIssueView {
                    issue_id: id,
                    project_id: project.to_owned(),
                    number: row.get(0)?,
                    title: row.get(1)?,
                    description: row.get(2)?,
                    version: row.get(3)?,
                    workflow_id: row.get(4)?,
                    workflow_name: row.get(13)?,
                    effective_status: Some(issues::projected_status(row, 15)?),
                    workflow_revision: row.get(5)?,
                    workflow_state: row.get(6)?,
                    workflow_state_name: row.get(7)?,
                    workflow_state_kind: row.get(8)?,
                    state_entry_version: row.get(9)?,
                    manually_parked: row.get(10)?,
                    proposal_status: row.get(11)?,
                    labels: Vec::new(),
                    duplicate_of: None,
                    parent: relations.parent,
                    children: relations.children,
                    children_truncated: relations.children_truncated,
                    blockers: relations.blockers,
                    blockers_truncated: relations.blockers_truncated,
                    blocked_by: relations.blocked_by,
                    blocked_by_truncated: relations.blocked_by_truncated,
                    blocks: relations.blocks,
                    blocks_truncated: relations.blocks_truncated,
                })
            },
        )?;
        detail.labels = issue_labels::read(&tx, &issue)?;
        if let Some((target, peer_project)) =
            visible_peers(&tx, scope, &issue, Relation::DuplicateOf, 1)?.pop()
        {
            canonical_in_project(&tx, &target, &peer_project)?;
            detail.duplicate_of = Some(target);
        }
        Ok(detail)
    }
}
