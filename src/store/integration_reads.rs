//! Narrow shared issue views for a project-scoped read grant.
use super::*;
use crate::integration_grant::Capability;
use external_project_grants::GrantScope;

const RELATION_PAGE: usize = 32;

#[derive(serde::Serialize, ts_rs::TS)]
struct BlockerRef {
    issue_id: String,
    canonical_issue_id: String,
}

#[derive(serde::Serialize, ts_rs::TS)]
pub(crate) struct IntegrationIssueView {
    issue_id: Uuid,
    project_id: String,
    number: i64,
    title: String,
    description: Option<String>,
    version: i64,
    workflow_id: String,
    workflow_revision: i64,
    workflow_state: Option<String>,
    workflow_state_name: Option<String>,
    workflow_state_kind: Option<String>,
    state_entry_version: Option<i64>,
    proposal_status: Option<String>,
    manually_parked: bool,
    labels: Vec<String>,
    duplicate_of: Option<String>,
    blocked_by: Vec<BlockerRef>,
    blocked_by_truncated: bool,
    blocks: Vec<String>,
    blocks_truncated: bool,
}

#[derive(Clone, Copy)]
enum Relation {
    BlockedBy,
    Blocks,
    DuplicateOf,
}

fn visible_peers(
    tx: &Transaction<'_>,
    grant: &external_project_grants::GrantObservation,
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
    let sql = format!(
        "SELECT p.peer,i.project_id FROM ({peers}) p
         CROSS JOIN issues i ON i.id=p.peer
         WHERE ?2 OR EXISTS(SELECT 1 FROM external_project_grant_members
                            WHERE grant_id=?3 AND project_id=i.project_id)
         ORDER BY p.peer LIMIT ?4"
    );
    let mut stmt = tx.prepare_cached(&sql)?;
    let rows = stmt.query_map(
        params![
            issue,
            grant.scope == GrantScope::All,
            grant.grant_id.to_string(),
            limit
        ],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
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

impl Store {
    pub(crate) fn show_project_issue_for_integration(
        &self,
        key: &str,
        project: &str,
        reference: &str,
    ) -> Result<IntegrationIssueView> {
        let tx = self.db.unchecked_transaction()?;
        let grant = external_project_grants::read_project_grant(
            &tx,
            &self.keys,
            key,
            project,
            Capability::ReadIssues,
        )?;
        let id = issues::resolve_project_path_issue(&tx, project, reference)?;
        let issue = id.to_string();
        let mut detail = tx.query_row(
            "SELECT i.number,i.task,i.description,i.version,i.workflow_id,h.revision,
                    i.workflow_state,s.name,s.kind,i.state_entry_version,i.manually_parked,
                    (SELECT coalesce(p.decision,'pending') FROM proposals p WHERE p.child=i.id)
             FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id
             LEFT JOIN workflow_states s ON (s.revision,s.id)=(h.revision,i.workflow_state)
             WHERE i.id=?1 AND i.project_id=?2",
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
                    workflow_revision: row.get(5)?,
                    workflow_state: row.get(6)?,
                    workflow_state_name: row.get(7)?,
                    workflow_state_kind: row.get(8)?,
                    state_entry_version: row.get(9)?,
                    manually_parked: row.get(10)?,
                    proposal_status: row.get(11)?,
                    labels: Vec::new(),
                    duplicate_of: None,
                    blocked_by: Vec::new(),
                    blocked_by_truncated: false,
                    blocks: Vec::new(),
                    blocks_truncated: false,
                })
            },
        )?;
        detail.labels = issue_labels::read(&tx, &issue)?;
        if let Some((target, peer_project)) =
            visible_peers(&tx, &grant, &issue, Relation::DuplicateOf, 1)?.pop()
        {
            canonical_in_project(&tx, &target, &peer_project)?;
            detail.duplicate_of = Some(target);
        }
        let mut blockers =
            visible_peers(&tx, &grant, &issue, Relation::BlockedBy, RELATION_PAGE + 1)?;
        detail.blocked_by_truncated = blockers.len() > RELATION_PAGE;
        blockers.truncate(RELATION_PAGE);
        for (issue_id, peer_project) in blockers {
            let canonical_issue_id = canonical_in_project(&tx, &issue_id, &peer_project)?;
            detail.blocked_by.push(BlockerRef {
                issue_id,
                canonical_issue_id,
            });
        }
        let mut dependents =
            visible_peers(&tx, &grant, &issue, Relation::Blocks, RELATION_PAGE + 1)?;
        detail.blocks_truncated = dependents.len() > RELATION_PAGE;
        dependents.truncate(RELATION_PAGE);
        detail.blocks = dependents.into_iter().map(|(id, _)| id).collect();
        Ok(detail)
    }
}
