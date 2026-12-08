//! Activity discovery for authorized external actors.
use super::*;
use serde::Serialize;
use shunt::activity::{ACTOR_SNAPSHOT_LIMIT_CONFLICT, Membership};

mod resume;

pub(crate) use resume::TOKEN_LEN as QUALIFIED_RESUME_TOKEN_LEN;

const SNAPSHOT_LIMIT: usize = 128;
const PAGE_LIMIT: usize = 64;

const QUALIFIED_ROUTE_LIMIT: usize = 8192;
const QUALIFIED_SNAPSHOT_LIMIT: usize = 1024;
const QUALIFIED_ROUTE_OVERFLOW: &str =
    "qualified actor snapshot exceeds 8192 project and grant route candidates";
const QUALIFIED_SNAPSHOT_OVERFLOW: &str = "qualified actor snapshot exceeds 1024 matching issues";

pub(crate) struct QualifiedActorSnapshot {
    pub position: QualifiedActorPosition,
    pub issues: Vec<QualifiedActorIssue>,
}

// Only a complete snapshot or a successful page can supply a position.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct QualifiedActorPosition {
    project: String,
    grant_id: Uuid,
    principal: integration_keys::Principal,
    snapshot: i64,
    issue: Option<Uuid>,
    last: Option<QualifiedEventKey>,
}

#[derive(Clone, PartialEq, Eq)]
struct QualifiedEventKey {
    sequence: i64,
    related_issue: Option<Uuid>,
}

pub(crate) struct QualifiedActorPage {
    pub events: Vec<QualifiedActorEvent>,
    pub position: QualifiedActorPosition,
    pub more: bool,
}

#[derive(serde::Serialize, ts_rs::TS)]
pub(crate) struct QualifiedActorEvent {
    pub issue_id: Uuid,
    pub membership: Membership,
    pub workflow_revision: u32,
    pub workflow_state: Uuid,
    pub issue_version: i64,
}

#[derive(serde::Serialize, ts_rs::TS)]
pub(crate) struct QualifiedActorIssue {
    pub issue_id: Uuid,
    pub workflow_revision: u32,
    pub workflow_state: Uuid,
    pub state_entry_version: i64,
    pub version: i64,
}

pub(crate) struct ActorActivity {
    pub(crate) principal: integration_keys::Principal,
    grant_id: Uuid,
    pub(crate) replay_floor: i64,
    pub high_water: i64,
    pub issues: Vec<ActorIssue>,
    pub state: Option<WorkflowStateId>,
    pub kind: Option<String>,
}

#[derive(Serialize, ts_rs::TS)]
pub(crate) struct ActorIssue {
    issue_id: String,
    workflow_revision: u32,
    workflow_state: String,
    state_entry_version: i64,
    version: i64,
}

#[derive(Serialize, ts_rs::TS)]
#[serde(tag = "membership", rename_all = "snake_case")]
pub(crate) enum ActorEvent {
    Entered(ActorChange),
    Updated(ActorChange),
    Exited { sequence: i64, issue_id: String },
}

#[derive(Serialize, ts_rs::TS)]
pub(crate) struct ActorChange {
    sequence: i64,
    timestamp: i64,
    issue_id: String,
    kind: String,
    workflow_revision: u32,
    workflow_state: Option<String>,
    issue_version: Option<i64>,
}

#[derive(Clone)]
pub(crate) struct Position {
    sequence: i64,
    related_issue: String,
}

pub(crate) struct ActorPage {
    pub events: Vec<ActorEvent>,
    pub through: i64,
    pub more: Option<Position>,
}

// Bound both input branches before matching membership. Seek related rows
// using the last projected issue rather than rescanning a large fanout.
// Look up the project only after choosing the bounded page.
const ACTIVITY_SQL: &str = "
    WITH primary_rows AS (
        SELECT sequence,0 AS related,issue_id,timestamp,kind,workflow_state,from_state,issue_version,
               definition_revision
        FROM activity WHERE sequence>?1 AND sequence<=?4 AND issue_id IS NOT NULL
        ORDER BY sequence LIMIT ?5
    ), related_rows AS (
        SELECT r.sequence,1 AS related,r.issue_id,a.timestamp,r.kind,r.workflow_state,
               NULL AS from_state,r.issue_version,r.definition_revision
        FROM activity_related r INDEXED BY actor_activity_sequence
        JOIN activity a ON a.sequence=r.sequence AND a.issue_id IS NOT NULL
        WHERE (r.sequence,r.issue_id)>(?2,?3) AND r.sequence<=?4
        ORDER BY r.sequence,r.issue_id LIMIT ?5
    ), page AS (
        SELECT * FROM primary_rows UNION ALL SELECT * FROM related_rows
        ORDER BY sequence,related,issue_id LIMIT ?5
    )
    SELECT page.*,EXISTS(SELECT 1 FROM actor_route_activity audience
               WHERE audience.grant_id=?6 AND audience.project_id=?7
                 AND (audience.sequence,audience.issue_id)= (page.sequence,page.issue_id) AND audience.related=page.related)
    FROM page
    ORDER BY page.sequence,page.related,page.issue_id";

// Seek the two exact destination ranges independently before checking
// effective readiness or sorting. Unrelated projects and actors cannot
// inflate the number of physical route rows examined under the store lock.
const QUALIFIED_CANDIDATES: &str = "
    WITH named AS MATERIALIZED (
        SELECT issue_id FROM agent_routes INDEXED BY agent_routes_project
        WHERE project_id=?1 AND outcome='external_actor' AND target=?2 LIMIT ?3
    ), wildcard AS MATERIALIZED (
        SELECT issue_id FROM agent_routes INDEXED BY agent_routes_project
        WHERE project_id=?1 AND outcome='any_actor' AND target IS NULL LIMIT ?3
    ), candidates AS MATERIALIZED (
        SELECT issue_id FROM named UNION ALL SELECT issue_id FROM wildcard LIMIT ?3
    )";

// Read at most one lookahead per branch, then merge before decoding payloads.
// Cap identifier bytes even on a malformed image. The related payload join
// uses only the projected row and has no dependency on the primary subject.
// Qualified transitions record their authorizing grant after the route exit.
// Only the exit describes queue membership.
const QUALIFIED_PAGE_SQL: &str = "
    WITH primary_keys AS (
        SELECT x.sequence,0 AS related,CASE WHEN octet_length(x.issue_id)=36 THEN x.issue_id END AS issue_id
        FROM actor_route_activity x JOIN activity a ON (a.sequence,a.issue_id)=(x.sequence,x.issue_id)
        WHERE x.project_id=?1 AND x.grant_id=?2 AND x.related=0 AND x.sequence>?3 AND a.kind<>'issue_transitioned'
        ORDER BY x.sequence LIMIT ?7
    ), related_keys AS (
        SELECT x.sequence,1 AS related,CASE WHEN octet_length(x.issue_id)=36 THEN x.issue_id END AS issue_id
        FROM actor_route_activity x JOIN activity_related r ON (r.sequence,r.issue_id)=(x.sequence,x.issue_id)
        WHERE x.project_id=?1 AND x.grant_id=?2 AND x.related=1
          AND (x.sequence,x.issue_id)>=(?4,?5) AND NOT (?6 AND (x.sequence,x.issue_id)=(?4,?5))
        ORDER BY x.sequence,x.issue_id LIMIT ?7
    ), page AS MATERIALIZED (
        SELECT * FROM primary_keys UNION ALL SELECT * FROM related_keys
        ORDER BY sequence,related,issue_id LIMIT ?7
    )
    SELECT k.sequence,k.related,k.issue_id,
           CASE a.kind WHEN 'route_entered' THEN 1 WHEN 'route_exited' THEN 2 ELSE 0 END,
           coalesce(a.definition_revision,r.definition_revision),
           CASE WHEN octet_length(coalesce(a.workflow_state,r.workflow_state))=36
                THEN coalesce(a.workflow_state,r.workflow_state) END,
           coalesce(a.issue_version,r.issue_version)
    FROM page k
    LEFT JOIN activity a ON NOT k.related AND a.sequence=k.sequence
    LEFT JOIN activity_related r ON k.related AND (r.issue_id,r.sequence)=(k.issue_id,k.sequence)
    ORDER BY k.sequence,k.related,k.issue_id";

// One subject already protected by the live grant and current route. Seek
// its projected rows directly rather than scanning another issue's events.
const QUALIFIED_ISSUE_PAGE_SQL: &str = "
    WITH candidates AS MATERIALIZED (
        SELECT x.sequence, x.related, x.issue_id
          FROM actor_route_activity x INDEXED BY actor_route_activity_subject
          LEFT JOIN activity a ON x.related=0 AND a.sequence=x.sequence
         WHERE x.issue_id=?1 AND x.sequence>=?2
           AND (x.sequence,x.related)>(?2,?3)
           AND x.project_id=?4 AND x.grant_id=?5
           AND (x.related=1 OR a.kind<>'issue_transitioned')
         ORDER BY x.sequence,x.related LIMIT ?6
    )
    SELECT k.sequence,k.related,k.issue_id,
           CASE a.kind WHEN 'route_entered' THEN 1 WHEN 'route_exited' THEN 2 ELSE 0 END,
           coalesce(a.definition_revision,r.definition_revision),
           CASE WHEN octet_length(coalesce(a.workflow_state,r.workflow_state))=36
                THEN coalesce(a.workflow_state,r.workflow_state) END,
           coalesce(a.issue_version,r.issue_version)
    FROM candidates k
    LEFT JOIN activity a ON NOT k.related AND (a.issue_id,a.sequence)=(k.issue_id,k.sequence)
    LEFT JOIN activity_related r ON k.related AND (r.issue_id,r.sequence)=(k.issue_id,k.sequence)
    ORDER BY k.sequence,k.related";

fn qualified_uuid(row: &rusqlite::Row<'_>, index: usize) -> Result<Uuid> {
    row.get::<_, Option<String>>(index)?
        .as_deref()
        .and_then(shunt::context::parse_canonical_uuid)
        .ok_or(Error::InvalidActivity)
}

fn qualified_versions(
    row: &rusqlite::Row<'_>,
    revision: usize,
    version: usize,
) -> Result<(u32, i64)> {
    let revision = row.get(revision)?;
    let version = row.get(version)?;
    if revision == 0 || version <= 0 {
        return Err(Error::InvalidActivity);
    }
    Ok((revision, version))
}

pub(crate) fn verify_provenance(db: &Connection) -> anyhow::Result<()> {
    // Reuse the runtime discriminator when inspecting an offline image.
    let consistent: bool = db.query_row(
        "SELECT NOT EXISTS(
             SELECT 1 FROM activity a LEFT JOIN runs r ON r.id=a.run_id
             WHERE NOT a.valid_subject OR (
               a.issue_id IS NULL AND a.run_id IS NOT NULL
               AND (r.id IS NULL OR r.issue_id IS NOT NULL OR a.claim_id IS NOT NULL
                    OR a.route_actor IS NOT NULL OR a.definition_revision IS NOT NULL)))
         AND NOT EXISTS(
             SELECT 1 FROM activity a JOIN issues i ON i.id=a.issue_id
             LEFT JOIN workflow_definitions d ON d.revision=a.definition_revision
             WHERE d.workflow_id IS NOT coalesce((
                   SELECT source.workflow_id FROM direct_move_audit move
                   JOIN workflow_definitions source ON source.revision=move.source_revision
                   WHERE move.issue_id=a.issue_id AND move.sequence>a.sequence
                   ORDER BY move.sequence LIMIT 1),i.workflow_id)
                 OR (a.workflow_revision IS NOT NULL AND a.workflow_revision IS NOT d.revision))
         AND NOT EXISTS(
             SELECT 1 FROM activity_related a JOIN issues i ON i.id=a.issue_id
             LEFT JOIN workflow_definitions d ON d.revision=a.definition_revision
             WHERE d.workflow_id IS NOT coalesce((
                   SELECT source.workflow_id FROM direct_move_audit move
                   JOIN workflow_definitions source ON source.revision=move.source_revision
                   WHERE move.issue_id=a.issue_id AND move.sequence>a.sequence
                   ORDER BY move.sequence LIMIT 1),i.workflow_id))
         AND NOT EXISTS (
             SELECT 1 FROM activity_related r JOIN activity a ON a.sequence=r.sequence
             WHERE a.issue_id IS NULL AND (a.kind<>'project_unarchived' OR r.kind<>a.kind)
         )",
        [],
        |row| row.get(0),
    )?;
    anyhow::ensure!(
        consistent,
        "missing or inconsistent workflow activity provenance"
    );
    Ok(())
}

impl Store {
    pub(crate) fn integration_actor_name(&self, bearer: &str) -> Result<String> {
        let principal = integration_keys::authorize(
            &self.db,
            &self.keys,
            integration_keys::Proof::Bearer(bearer),
        )?;
        integration_keys::actor_name(&self.db, principal.integration)
    }

    pub(crate) fn qualified_actor_snapshot(
        &mut self,
        key: &str,
        actor: &str,
        project: &str,
    ) -> Result<QualifiedActorSnapshot> {
        let tx = self.db.transaction()?;
        let scope = external_project_grants::explicit_grant(&tx, &self.keys, key, actor, project)?
            .ok_or(Error::Unauthorized)?;
        let grant_id = scope.grant.grant_id;
        let grant_key = grant_id.to_string();
        let high_water = activity::high_water(&tx)?;
        // Bound the exact route range in this transaction before checking
        // eligibility. Truncating the range could omit a matching route.
        let too_many: bool = tx.query_row(
            &format!("{QUALIFIED_CANDIDATES} SELECT count(*)>?4 FROM candidates"),
            params![
                project,
                actor,
                QUALIFIED_ROUTE_LIMIT + 1,
                QUALIFIED_ROUTE_LIMIT
            ],
            |row| row.get(0),
        )?;
        if too_many {
            return Err(Error::Conflict(QUALIFIED_ROUTE_OVERFLOW));
        }
        let mut issues = Vec::new();
        {
            // Transfer only fixed-width identifiers and integers from SQLite.
            // A malformed identifier fails the whole snapshot.
            let mut query=tx.prepare(&format!(
                "{QUALIFIED_CANDIDATES}
                 SELECT CASE WHEN octet_length(i.id)=36 THEN i.id END,r.workflow_revision,
                     CASE WHEN octet_length(r.state_id)=36 THEN r.state_id END,r.state_entry_version,r.issue_version
                 FROM candidates candidate
                 CROSS JOIN agent_routes r ON r.issue_id=candidate.issue_id
                 CROSS JOIN issues i ON i.id=candidate.issue_id
                 WHERE i.strikes<?4 AND EXISTS(
                       SELECT 1 FROM actor_route_projection projected
                       WHERE projected.issue_id=candidate.issue_id AND projected.grant_id=?5)
                 ORDER BY i.number LIMIT ?6"
            ))?;
            let mut rows = query.query(params![
                project,
                actor,
                QUALIFIED_ROUTE_LIMIT + 1,
                STALL_LIMIT.get(),
                grant_key,
                QUALIFIED_SNAPSHOT_LIMIT + 1
            ])?;
            while let Some(row) = rows.next()? {
                if issues.len() == QUALIFIED_SNAPSHOT_LIMIT {
                    return Err(Error::Conflict(QUALIFIED_SNAPSHOT_OVERFLOW));
                }
                let (workflow_revision, version) = qualified_versions(row, 1, 4)?;
                issues.push(QualifiedActorIssue {
                    issue_id: qualified_uuid(row, 0)?,
                    workflow_revision,
                    workflow_state: qualified_uuid(row, 2)?,
                    state_entry_version: row.get(3)?,
                    version,
                });
            }
        }
        tx.commit()?;
        Ok(QualifiedActorSnapshot {
            position: QualifiedActorPosition {
                project: project.to_owned(),
                grant_id,
                principal: scope.principal,
                snapshot: high_water,
                issue: None,
                last: None,
            },
            issues,
        })
    }

    pub(crate) fn qualified_actor_issue_snapshot(
        &mut self,
        key: &str,
        actor: &str,
        project: &str,
        issue: Uuid,
    ) -> Result<(QualifiedActorPosition, QualifiedActorIssue)> {
        let tx = self.db.transaction()?;
        let scope = external_project_grants::explicit_grant(&tx, &self.keys, key, actor, project)?
            .ok_or(Error::Unauthorized)?;
        let grant_id = scope.grant.grant_id;
        let id = issue.to_string();
        transitions::current_integration_route(&tx, issue, project, actor, grant_id)?;
        let (workflow_revision, state, state_entry_version, version) = tx.query_row(
            "SELECT revision,workflow_state,state_entry_version,version
               FROM actor_route_projection WHERE issue_id=?1 AND grant_id=?2 AND project_id=?3",
            params![id, grant_id.to_string(), project],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get::<_, String>(1)?,
                    row.get(2)?,
                    row.get(3)?,
                ))
            },
        )?;
        let workflow_state =
            shunt::context::parse_canonical_uuid(&state).ok_or(Error::InvalidActivity)?;
        let snapshot = activity::high_water(&tx)?;
        tx.commit()?;
        Ok((
            QualifiedActorPosition {
                project: project.to_owned(),
                grant_id,
                principal: scope.principal,
                snapshot,
                issue: Some(issue),
                last: None,
            },
            QualifiedActorIssue {
                issue_id: issue,
                workflow_revision,
                workflow_state,
                state_entry_version,
                version,
            },
        ))
    }

    pub(crate) fn resolve_qualified_actor_issue_watch(
        &mut self,
        key: &str,
        actor: &str,
        project: &str,
        reference: &str,
    ) -> Result<Uuid> {
        let tx = self.db.transaction()?;
        let scope = external_project_grants::explicit_grant(&tx, &self.keys, key, actor, project)?
            .ok_or(Error::Unauthorized)?;
        let issue = transitions::resolve_integration_issue(&tx, project, reference)?;
        transitions::current_integration_route(&tx, issue, project, actor, scope.grant.grant_id)?;
        tx.commit()?;
        Ok(issue)
    }

    pub(crate) fn qualified_actor_replay(
        &mut self,
        key: &str,
        actor: &str,
        project: &str,
        position: &QualifiedActorPosition,
    ) -> Result<QualifiedActorPage> {
        let tx = self.db.transaction()?;
        let scope = external_project_grants::explicit_grant(&tx, &self.keys, key, actor, project)?
            .filter(|scope| {
                project == position.project
                    && scope.grant.grant_id == position.grant_id
                    && scope.principal == position.principal
            })
            .ok_or(Error::Unauthorized)?;
        if position.snapshot < scope.replay_floor
            || position
                .last
                .as_ref()
                .is_some_and(|last| last.sequence <= position.snapshot)
        {
            return Err(Error::InvalidActivity);
        }

        if let Some(issue) = position.issue {
            transitions::current_integration_route(
                &tx,
                issue,
                project,
                actor,
                scope.grant.grant_id,
            )?;
        }
        let mut page = QualifiedActorPage {
            events: Vec::with_capacity(PAGE_LIMIT),
            position: position.clone(),
            more: false,
        };
        let related_after = position.last.as_ref().and_then(|last| last.related_issue);
        let primary_sequence = position
            .last
            .as_ref()
            .map_or(position.snapshot, |last| last.sequence);
        // At snapshot completion skip the entire boundary sequence. A
        // primary event in a later page can be followed by related rows at
        // its own sequence. An already emitted related key is excluded.
        if let Some(related_sequence) = position
            .last
            .as_ref()
            .map(|last| last.sequence)
            .or_else(|| position.snapshot.checked_add(1))
        {
            let mut query;
            let mut rows = if let Some(issue) = position.issue {
                query = tx.prepare(QUALIFIED_ISSUE_PAGE_SQL)?;
                query.query(params![
                    issue.to_string(),
                    primary_sequence,
                    position.last.is_none() || related_after.is_some(),
                    project,
                    position.grant_id.to_string(),
                    PAGE_LIMIT + 1,
                ])?
            } else {
                query = tx.prepare(QUALIFIED_PAGE_SQL)?;
                query.query(params![
                    project,
                    position.grant_id.to_string(),
                    primary_sequence,
                    related_sequence,
                    related_after
                        .map(|issue| issue.to_string())
                        .unwrap_or_default(),
                    related_after.is_some(),
                    PAGE_LIMIT + 1,
                ])?
            };
            while let Some(row) = rows.next()? {
                if page.events.len() == PAGE_LIMIT {
                    page.more = true;
                    break;
                }
                let issue_id = qualified_uuid(row, 2)?;
                let (workflow_revision, issue_version) = qualified_versions(row, 4, 6)?;
                let membership = match row.get::<_, u8>(3)? {
                    1 => Membership::Entered,
                    2 => Membership::Exited,
                    _ => Membership::Updated,
                };
                page.events.push(QualifiedActorEvent {
                    issue_id,
                    membership,
                    workflow_revision,
                    workflow_state: qualified_uuid(row, 5)?,
                    issue_version,
                });
                page.position.last = Some(QualifiedEventKey {
                    sequence: row.get(0)?,
                    related_issue: row.get::<_, bool>(1)?.then_some(issue_id),
                });
            }
        }
        tx.commit()?;
        Ok(page)
    }

    pub(crate) fn open_actor_activity(
        &mut self,
        key: &str,
        snapshot: bool,
        state: Option<WorkflowStateId>,
        kind: Option<String>,
    ) -> Result<ActorActivity> {
        let tx = self.db.transaction()?;
        let principal =
            integration_keys::authorize(&tx, &self.keys, integration_keys::Proof::Bearer(key))?;
        let scope =
            external_project_grants::project_grant_for(&tx, principal, agent_work::PROJECT)?
                .ok_or(Error::Unauthorized)?;
        let high_water = activity::high_water(&tx)?;
        let mut issues = Vec::new();
        if snapshot {
            let mut query = tx.prepare(
                "SELECT r.issue_id,r.revision,r.workflow_state,r.state_entry_version,r.version
                 FROM current_actor_routes r JOIN issues i ON i.id=r.issue_id
                 WHERE r.grant_id=?3 AND (?1 IS NULL OR r.workflow_state=?1)
                   AND i.strikes<?4
                 ORDER BY r.number LIMIT ?2",
            )?;
            let mut rows = query.query(params![
                state.as_ref().map(WorkflowStateId::as_str),
                SNAPSHOT_LIMIT + 1,
                scope.grant.grant_id.to_string(),
                STALL_LIMIT.get(),
            ])?;
            while let Some(row) = rows.next()? {
                if issues.len() == SNAPSHOT_LIMIT {
                    return Err(Error::Conflict(ACTOR_SNAPSHOT_LIMIT_CONFLICT));
                }
                issues.push(ActorIssue {
                    issue_id: row.get(0)?,
                    workflow_revision: row.get(1)?,
                    workflow_state: row.get(2)?,
                    state_entry_version: row.get(3)?,
                    version: row.get(4)?,
                });
            }
        }
        tx.commit()?;
        Ok(ActorActivity {
            principal,
            grant_id: scope.grant.grant_id,
            replay_floor: scope.replay_floor,
            high_water,
            issues,
            state,
            kind,
        })
    }

    pub(crate) fn check_actor_activity(&self, query: &ActorActivity) -> Result<()> {
        external_project_grants::project_grant_for(&self.db, query.principal, agent_work::PROJECT)?
            .filter(|scope| scope.grant.grant_id == query.grant_id)
            .map(|_| ())
            .ok_or(Error::Unauthorized)
    }

    pub(crate) fn actor_activity_page(
        &self,
        query: &ActorActivity,
        after: i64,
        through: i64,
        position: Option<Position>,
        since: Option<i64>,
        until: Option<i64>,
    ) -> Result<ActorPage> {
        self.check_actor_activity(query)?;
        let mut stmt = self.db.prepare(ACTIVITY_SQL)?;
        if through == after {
            return Ok(ActorPage {
                events: Vec::new(),
                through,
                more: None,
            });
        }
        let (primary_after, related_sequence, related_issue) =
            position.as_ref().map_or((after, after + 1, ""), |p| {
                (p.sequence, p.sequence, p.related_issue.as_str())
            });
        let mut rows = stmt.query(params![
            primary_after,
            related_sequence,
            related_issue,
            through,
            PAGE_LIMIT + 1,
            query.grant_id.to_string(),
            agent_work::PROJECT
        ])?;
        let mut last = None;
        let mut events = Vec::new();
        for count in 0..=PAGE_LIMIT {
            let Some(row) = rows.next()? else { break };
            if count == PAGE_LIMIT {
                return Ok(ActorPage {
                    events,
                    through: after,
                    more: last,
                });
            }
            let sequence: i64 = row.get(0)?;
            let related: bool = row.get(1)?;
            let issue_id: Option<String> = row.get(2)?;
            last = Some(Position {
                sequence,
                related_issue: if related {
                    issue_id.clone().ok_or(Error::InvalidActivity)?
                } else {
                    String::new()
                },
            });
            // Advance the raw position even when the projection is out of scope.
            let Some(issue_id) = issue_id else { continue };
            if !row.get::<_, bool>(9)? {
                continue;
            }
            let timestamp: i64 = row.get(3)?;
            if since.is_some_and(|bound| timestamp < bound)
                || until.is_some_and(|bound| timestamp >= bound)
            {
                continue;
            }
            let kind: String = row.get(4)?;
            if matches!(
                kind.as_str(),
                "issue_runner_opted_in" | "issue_runner_opted_out"
            ) {
                continue;
            }
            let state: Option<String> = row.get(5)?;
            if query
                .state
                .as_ref()
                .is_some_and(|filter| Some(filter.as_str()) != state.as_deref())
            {
                continue;
            }
            let revision: u32 = row.get(8)?;
            let membership = match kind.as_str() {
                "route_entered" => Membership::Entered,
                "route_exited" => Membership::Exited,
                _ => Membership::Updated,
            };
            if membership == Membership::Updated
                && query.kind.as_ref().is_some_and(|filter| filter != &kind)
            {
                continue;
            }
            let event = match membership {
                Membership::Exited => ActorEvent::Exited { sequence, issue_id },
                Membership::Entered | Membership::Updated => {
                    let change = ActorChange {
                        sequence,
                        timestamp,
                        issue_id,
                        kind,
                        workflow_revision: revision,
                        workflow_state: state,
                        issue_version: row.get(7)?,
                    };
                    if membership == Membership::Entered {
                        ActorEvent::Entered(change)
                    } else {
                        ActorEvent::Updated(change)
                    }
                }
            };
            events.push(event);
        }
        Ok(ActorPage {
            events,
            through,
            more: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::StatementStatus;

    fn snapshot_project(store: &mut Store, project: &str) -> Result<()> {
        store.owner_create_project(
            "test-user",
            crate::project_pause::CreateProject {
                id: project.into(),
                name: project.into(),
                workflow_id: definitions::STARTER_WORKFLOW,
                workflow_revision: WORKFLOW_REVISION,
            },
        )?;
        Ok(())
    }

    #[test]
    fn qualified_snapshot_is_complete_and_rejects_overflow_before_returning() -> anyhow::Result<()>
    {
        use external_project_grants::GrantRequest;
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        for project in ["ops", "peer", "outside"] {
            snapshot_project(&mut store, project)?;
        }
        store.db.execute(
            "WITH RECURSIVE numbers(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM numbers WHERE n<?)
             INSERT INTO issues(project_id,number,id,task)
             SELECT 'ops',n,printf('aaaaaaaa-0000-4000-8000-%012d',n),'existing' FROM numbers",
            [QUALIFIED_SNAPSHOT_LIMIT + 1],
        )?;
        store.db.execute(
            "INSERT INTO issues(project_id,number,id,task)
             VALUES ('peer',1,'bbbbbbbb-0000-4000-8000-000000000001','peer'),
                    ('default',1,'cccccccc-0000-4000-8000-000000000001','default')",
            [],
        )?;
        let grant = store
            .fixture_set_external_project_grant(
                "test-user",
                0,
                GrantRequest::Selected(&["ops".into(), "peer".into(), "default".into()]),
            )?
            .unwrap();
        let insert_routes = |store: &Store, through: usize| -> Result<()> {
            store.db.execute(
                "INSERT INTO agent_routes(
                     issue_id,issue_version,state_entry_version,project_id,workflow_id,state_id,
                     workflow_revision,policy_revision,decision_id,outcome,target,pairs
                 )
                 SELECT i.id,i.version,i.state_entry_version,i.project_id,i.workflow_id,i.workflow_state,
                        h.revision,p.revision,i.id,'external_actor','tracer',NULL
                 FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id CROSS JOIN routing_policy p
                 WHERE i.number<=?1 ON CONFLICT(issue_id) DO NOTHING",
                [through],
            )?;
            Ok(())
        };
        insert_routes(&store, QUALIFIED_SNAPSHOT_LIMIT)?;
        let high_water = activity::high_water(&store.db)?;
        let snapshot = store.qualified_actor_snapshot("sk-she-test", "tracer", "ops")?;
        assert_eq!(snapshot.position.grant_id, grant.grant_id);
        assert_eq!(snapshot.position.snapshot, high_water);
        assert_eq!(snapshot.issues.len(), QUALIFIED_SNAPSHOT_LIMIT);
        for (index, issue) in snapshot.issues.iter().enumerate() {
            assert_eq!(
                issue.issue_id.to_string(),
                format!("aaaaaaaa-0000-4000-8000-{:012}", index + 1)
            );
            assert_eq!(issue.workflow_revision, WORKFLOW_REVISION);
            assert_eq!(
                issue.workflow_state.to_string(),
                WorkflowStateId::IMPLEMENT.as_str()
            );
            assert_eq!((issue.state_entry_version, issue.version), (1, 1));
        }
        assert_eq!(
            store
                .qualified_actor_snapshot("sk-she-test", "tracer", "peer")?
                .issues
                .len(),
            1
        );
        assert_eq!(
            store
                .open_actor_activity("sk-she-test", true, None, None)?
                .issues
                .len(),
            1
        );
        assert_eq!(
            store
                .qualified_actor_snapshot("sk-she-test", "tracer", "default")?
                .issues
                .len(),
            1
        );
        for (key, actor, project) in [
            ("sk-she-test", "tracer", "outside"),
            ("sk-she-test", "other", "ops"),
            ("test-user", "tracer", "ops"),
        ] {
            assert!(matches!(
                store.qualified_actor_snapshot(key, actor, project),
                Err(Error::Unauthorized)
            ));
        }
        insert_routes(&store, QUALIFIED_SNAPSHOT_LIMIT + 1)?;
        assert!(matches!(
            store.qualified_actor_snapshot("sk-she-test", "tracer", "ops"),
            Err(Error::Conflict(QUALIFIED_SNAPSHOT_OVERFLOW))
        ));
        store.db.execute(
            "DELETE FROM agent_routes WHERE project_id='ops' AND issue_id NOT IN
                  (SELECT id FROM issues WHERE project_id='ops' AND number=1)",
            [],
        )?;
        store.db.execute(
            "WITH RECURSIVE numbers(n) AS (VALUES(?1) UNION ALL SELECT n+1 FROM numbers WHERE n<?2)
             INSERT INTO issues(project_id,number,id,task)
             SELECT 'ops',n,printf('aaaaaaaa-0000-4000-8000-%012d',n),'unmatched' FROM numbers",
            params![QUALIFIED_SNAPSHOT_LIMIT + 2, QUALIFIED_ROUTE_LIMIT + 1],
        )?;
        let sparse = store.qualified_actor_snapshot("sk-she-test", "tracer", "ops")?;
        assert_eq!(sparse.issues.len(), 1);
        assert_eq!(sparse.issues[0].issue_id, snapshot.issues[0].issue_id);

        // The overflow must precede eligibility filtering. Keep only one
        // eligible route even though this project and grant have 8193 rows.
        store.db.execute(
            "UPDATE issues SET strikes=? WHERE project_id='ops' AND number>1",
            [STALL_LIMIT],
        )?;
        insert_routes(&store, QUALIFIED_ROUTE_LIMIT + 1)?;
        assert!(matches!(
            store.qualified_actor_snapshot("sk-she-test", "tracer", "ops"),
            Err(Error::Conflict(QUALIFIED_ROUTE_OVERFLOW))
        ));
        assert_eq!(
            store
                .qualified_actor_snapshot("sk-she-test", "tracer", "peer")?
                .issues
                .len(),
            1
        );
        store.db.execute(
            "DELETE FROM agent_routes WHERE issue_id=
                 (SELECT id FROM issues WHERE project_id='ops' AND number=?)",
            [QUALIFIED_ROUTE_LIMIT + 1],
        )?;
        assert_eq!(
            store
                .qualified_actor_snapshot("sk-she-test", "tracer", "ops")?
                .issues
                .len(),
            1
        );
        store.db.execute(
            "INSERT INTO issues(project_id,number,id,task) VALUES ('peer',2,?,'invalid identifier')",
            ["x".repeat(4096)],
        )?;
        insert_routes(&store, 2)?;
        assert!(matches!(
            store.qualified_actor_snapshot("sk-she-test", "tracer", "peer"),
            Err(Error::InvalidActivity)
        ));
        assert_eq!(activity::high_water(&store.db)?, high_water);
        Ok(())
    }

    #[test]
    fn qualified_replay_seeks_exact_scope_and_preserves_same_sequence_fanout() -> anyhow::Result<()>
    {
        use external_project_grants::GrantRequest;
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let grant = store
            .fixture_set_external_project_grant("test-user", 0, GrantRequest::All)?
            .unwrap();
        for project in ["ops", "peer"] {
            snapshot_project(&mut store, project)?;
        }
        store.db.execute(
            "WITH RECURSIVE numbers(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM numbers WHERE n<?)
             INSERT INTO issues(project_id,number,id,task)
             SELECT 'ops',n,printf('aaaaaaaa-0000-4000-8000-%012d',n),'projected' FROM numbers
             UNION ALL SELECT 'peer',1,'bbbbbbbb-0000-4000-8000-000000000001','foreign'",
            [PAGE_LIMIT + 2],
        )?;
        store.db.execute(
            "INSERT INTO agent_routes(
                 issue_id,issue_version,state_entry_version,project_id,workflow_id,state_id,
                 workflow_revision,policy_revision,decision_id,outcome,target,pairs
             )
             SELECT i.id,i.version,i.state_entry_version,i.project_id,i.workflow_id,i.workflow_state,
                    h.revision,p.revision,i.id,'external_actor','tracer',NULL
             FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id CROSS JOIN routing_policy p",
            [],
        )?;
        let issue =
            |number| Uuid::parse_str(&format!("aaaaaaaa-0000-4000-8000-{number:012}")).unwrap();
        let primary = |store: &Store, project, kind| -> rusqlite::Result<i64> {
            store.db.query_row(
                "INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version)
                 SELECT ?2,'user',id,workflow_state,version FROM issues WHERE project_id=?1 AND number=1
                 RETURNING sequence",
                params![project, kind],
                |row| row.get(0),
            )
        };
        let related = |store: &Store, sequence, through| {
            store.db.execute(
                "INSERT INTO activity_related(sequence,issue_id,kind,workflow_state,issue_version)
                 SELECT ?1,id,'blocker_changed',workflow_state,version
                 FROM issues WHERE project_id='ops' AND number<=?2",
                params![sequence, through],
            )
        };
        let boundary = primary(&store, "ops", "comment_added")?;
        related(&store, boundary, 1)?;
        let snapshot = store.qualified_actor_snapshot("sk-she-test", "tracer", "ops")?;
        assert_eq!(snapshot.issues.len(), PAGE_LIMIT + 2);
        assert_eq!(snapshot.position.snapshot, boundary);
        let replay = |store: &mut Store, position: &QualifiedActorPosition| {
            store.qualified_actor_replay("sk-she-test", "tracer", "ops", position)
        };
        let empty = replay(&mut store, &snapshot.position)?;
        assert!(empty.events.is_empty() && !empty.more && empty.position == snapshot.position);

        let steps = |store: &Store| -> anyhow::Result<i32> {
            let mut query = store.db.prepare(QUALIFIED_PAGE_SQL)?;
            let mut rows = query.query(params![
                "ops",
                grant.grant_id.to_string(),
                boundary,
                boundary + 1,
                "",
                false,
                PAGE_LIMIT + 1,
            ])?;
            assert!(rows.next()?.is_none());
            drop(rows);
            Ok(query.get_status(StatementStatus::VmStep))
        };
        let before = steps(&store)?;
        store.db.execute_batch(
            "WITH RECURSIVE numbers(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM numbers WHERE n<16384)
             INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version)
             SELECT 'comment_added','user',i.id,i.workflow_state,i.version FROM issues i,numbers
             WHERE i.project_id='peer';
             INSERT INTO activity_related(sequence,issue_id,kind,workflow_state,issue_version)
             SELECT a.sequence,i.id,'blocker_changed',i.workflow_state,i.version
             FROM activity a JOIN issues i ON i.id=a.issue_id WHERE i.project_id='peer';",
        )?;
        let after = steps(&store)?;
        assert!(
            after <= before + 24 && after < 256,
            "{before} -> {after} SQLite VM steps"
        );
        let empty = replay(&mut store, &snapshot.position)?;
        assert!(empty.events.is_empty() && !empty.more && empty.position == snapshot.position);

        let fanout = primary(&store, "ops", "comment_added")?;
        related(&store, fanout, PAGE_LIMIT + 2)?;
        let foreign = primary(&store, "peer", "comment_added")?;
        related(&store, foreign, 1)?;
        let first = replay(&mut store, &snapshot.position)?;
        assert!(first.more);
        assert_eq!(first.events.len(), PAGE_LIMIT);
        assert_eq!(first.events[0].issue_id, issue(1));
        assert_eq!(first.events[1].issue_id, issue(1));
        assert_eq!(
            first.position.last.as_ref().unwrap().related_issue,
            Some(issue(PAGE_LIMIT - 1))
        );
        let token =
            store.seal_qualified_actor_resume("sk-she-test", "tracer", "ops", &first.position)?;
        let resumed = store.open_qualified_actor_resume("sk-she-test", "tracer", "ops", &token)?;
        assert!(resumed == first.position);
        let second = replay(&mut store, &resumed)?;
        assert!(!second.more);
        assert_eq!(
            second
                .events
                .iter()
                .map(|event| event.issue_id)
                .collect::<Vec<_>>(),
            [
                issue(PAGE_LIMIT),
                issue(PAGE_LIMIT + 1),
                issue(PAGE_LIMIT + 2),
                issue(1)
            ]
        );
        assert_eq!(second.position.last.as_ref().unwrap().sequence, foreign);
        for event in first.events.iter().chain(&second.events) {
            assert_eq!(event.membership, Membership::Updated);
            assert_eq!(event.issue_version, 1);
            assert_eq!(event.workflow_revision, WORKFLOW_REVISION);
            assert_eq!(
                event.workflow_state.to_string(),
                WorkflowStateId::IMPLEMENT.as_str()
            );
        }
        for (key, actor, project) in [
            ("test-user", "tracer", "ops"),
            ("sk-she-test", "other", "ops"),
            ("sk-she-test", "tracer", "peer"),
            ("sk-she-test", "tracer", "outside"),
            ("sk-she-test", "tracer", "default"),
        ] {
            assert!(matches!(
                store.qualified_actor_replay(key, actor, project, &snapshot.position),
                Err(Error::Unauthorized)
            ));
        }
        // All predates project birth. A position at the grant sequence is
        // already past the earlier boundary but still invalid for this project.
        let before_birth = QualifiedActorPosition {
            snapshot: grant.sequence,
            ..snapshot.position.clone()
        };
        assert!(matches!(
            replay(&mut store, &before_birth),
            Err(Error::InvalidActivity)
        ));
        let valid = primary(&store, "ops", "comment_added")?;
        store.db.execute(
            "UPDATE activity SET issue_version=2 WHERE sequence=?",
            [valid],
        )?;
        let malformed = primary(&store, "ops", "comment_added")?;
        store.db.execute(
            "UPDATE activity SET workflow_state=? WHERE sequence=?",
            params!["x".repeat(4096), malformed],
        )?;
        assert!(matches!(
            replay(&mut store, &second.position),
            Err(Error::InvalidActivity)
        ));
        store.db.execute(
            "UPDATE activity SET workflow_state=? WHERE sequence=?",
            params![WorkflowStateId::IMPLEMENT.as_str(), malformed],
        )?;
        // A malformed stored revision can bypass the foreign key in a damaged image.
        store.db.pragma_update(None, "foreign_keys", false)?;
        for (version, revision) in [(0, WORKFLOW_REVISION), (-1, WORKFLOW_REVISION), (1, 0)] {
            assert_eq!(
                store.db.execute(
                    "UPDATE activity SET issue_version=?,definition_revision=? WHERE sequence=?",
                    params![version, revision, malformed],
                )?,
                1
            );
            assert!(
                matches!(
                    replay(&mut store, &second.position),
                    Err(Error::InvalidActivity)
                ),
                "accepted version {version}, revision {revision}"
            );
        }
        store.db.execute(
            "UPDATE activity SET issue_version=1,definition_revision=? WHERE sequence=?",
            params![WORKFLOW_REVISION, malformed],
        )?;
        store.db.pragma_update(None, "foreign_keys", true)?;
        let retried = replay(&mut store, &second.position)?;
        assert_eq!(retried.events.len(), 2);
        assert_eq!(retried.events[0].issue_version, 2);
        assert_eq!(retried.events[1].issue_version, 1);
        assert_eq!(retried.position.last.as_ref().unwrap().sequence, malformed);
        Ok(())
    }

    #[test]
    fn qualified_snapshot_fences_revoked_and_restored_grants() -> anyhow::Result<()> {
        use crate::backup;
        use external_project_grants::GrantRequest;
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        snapshot_project(&mut store, "ops")?;
        store.create_in_project(
            "ops",
            CreateIssue {
                workflow_id: None,
                title: "qualified work".into(),
                description: None,
                request_id: Uuid::new_v4(),

                blocked_by: Default::default(),
                blocks: Default::default(),
                duplicate_of: None,
            },
        )?;
        store.install_destination(
            "test-user",
            ReplacePolicy {
                base_revision: 1,
                source: r#"package shunt.routing
destination := {"kind":"external_actor","actor":"tracer"}
"#
                .into(),
            },
        )?;
        let prior = store
            .fixture_set_external_project_grant("test-user", 0, GrantRequest::All)?
            .unwrap();
        let route = store.next_destination("ops")?.unwrap().evaluate().unwrap();
        store.publish_destination("ops", route)?;
        let original_snapshot = store.qualified_actor_snapshot("sk-she-test", "tracer", "ops")?;
        assert_eq!(original_snapshot.issues.len(), 1);
        let old = &original_snapshot.position;
        let token = store.seal_qualified_actor_resume("sk-she-test", "tracer", "ops", old)?;
        let open_resume = |store: &mut Store| {
            store.open_qualified_actor_resume("sk-she-test", "tracer", "ops", &token)
        };
        let replay =
            |store: &mut Store| store.qualified_actor_replay("sk-she-test", "tracer", "ops", old);
        drop(store);

        let scratch = tempfile::tempdir()?;
        let bundle = scratch.path().join("bundle");
        let restored = scratch.path().join("restored");
        let reference = schema_reference()?;
        backup::backup(&fixture.path(), &bundle, &reference)?;
        let mut store = fixture.open();
        assert!(open_resume(&mut store)? == *old);
        store.fixture_set_external_project_grant("test-user", 1, GrantRequest::Selected(&[]))?;
        assert!(matches!(
            store.qualified_actor_snapshot("sk-she-test", "tracer", "ops"),
            Err(Error::Unauthorized)
        ));
        assert!(matches!(replay(&mut store), Err(Error::Unauthorized)));
        assert!(matches!(open_resume(&mut store), Err(Error::Unauthorized)));
        drop(store);

        let report = backup::restore(&bundle, &restored, &reference)?;
        let mut store = fixture.open_path(&restored.join("shunt.sqlite"));
        assert!(matches!(
            store.qualified_actor_snapshot("sk-she-test", "tracer", "ops"),
            Err(Error::Unauthorized)
        ));
        assert!(matches!(replay(&mut store), Err(Error::Unauthorized)));
        assert!(matches!(open_resume(&mut store), Err(Error::Unauthorized)));
        store.activate_restored("test-user", report.restore.unwrap().restore_id, true)?;
        assert!(matches!(
            store.qualified_actor_snapshot("sk-she-test", "tracer", "ops"),
            Err(Error::Unauthorized)
        ));
        let fresh = store.fixture_register_integration("test-user")?;
        let current = store
            .fixture_set_external_project_grant("test-user", 2, GrantRequest::All)?
            .unwrap();
        assert_ne!(current.grant_id, prior.grant_id);
        assert!(matches!(replay(&mut store), Err(Error::Unauthorized)));
        assert!(matches!(open_resume(&mut store), Err(Error::Unauthorized)));
        assert!(matches!(
            store.open_qualified_actor_resume(&fresh, "tracer", "ops", &token),
            Err(Error::Invalid(_))
        ));
        let empty = store.qualified_actor_snapshot(&fresh, "tracer", "ops")?;
        assert_eq!(empty.position.grant_id, current.grant_id);
        assert!(empty.issues.is_empty());
        let route = store.next_destination("ops")?.unwrap().evaluate().unwrap();
        store.publish_destination("ops", route)?;
        let snapshot = store.qualified_actor_snapshot(&fresh, "tracer", "ops")?;
        assert_eq!(snapshot.position.grant_id, current.grant_id);
        assert_eq!(snapshot.issues.len(), 1);
        assert!(snapshot.position.snapshot > empty.position.snapshot);
        let page = store.qualified_actor_replay(&fresh, "tracer", "ops", &empty.position)?;
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].membership, Membership::Entered);
        assert_eq!(page.events[0].issue_id, snapshot.issues[0].issue_id);
        assert!(!page.more);
        Ok(())
    }

    #[test]
    fn actor_replay_and_tail_skip_foreign_projections_without_losing_position() -> anyhow::Result<()>
    {
        use super::super::recovery_tests::{Fixture, issue};

        let fixture = Fixture::new();
        let mut store = fixture.open();
        store.fixture_grant_default_actor("test-user").unwrap();
        let local = issue(&mut store).to_string();
        let sibling = Uuid::new_v4().to_string();
        store.db.execute(
            "INSERT INTO projects(id,name,default_workflow_id)
             SELECT 'sibling','sibling',default_workflow_id FROM configured_project JOIN projects USING(id)",
            [],
        )?;
        store.db.execute(
            "INSERT INTO issues(number,id,task,project_id) VALUES(1,?,'fixture','sibling')",
            [&sibling],
        )?;
        let after = activity::high_water(&store.db)?;
        store.db.execute(
            "WITH RECURSIVE repeated(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM repeated WHERE n<?1)
             INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version,route_actor)
             SELECT 'route_entered','server',?2,?3,1,?4 FROM repeated",
            params![PAGE_LIMIT, sibling, WorkflowStateId::IMPLEMENT.as_str(), agent_work::ACTOR_NAME],
        )?;
        let add_related = |store: &Store, sequence, projected: &str| -> Result<()> {
            store.db.execute(
                "INSERT INTO activity_related(sequence,issue_id,kind,workflow_state,issue_version)
                 VALUES(?,?,'blocking_relations_added',?,1)",
                params![sequence, projected, WorkflowStateId::IMPLEMENT.as_str()],
            )?;
            store.db.execute(
                "INSERT INTO actor_route_activity(issue_id,sequence,grant_id,project_id,related)
                 SELECT i.id,?,g.grant_id,i.project_id,1 FROM issues i
                 JOIN effective_actor_grant_projects g ON g.project_id=i.project_id
                 WHERE i.id=? AND g.actor='tracer'",
                params![sequence, projected],
            )?;
            Ok(())
        };
        let boundary = activity::high_water(&store.db)?;
        add_related(&store, boundary, &local)?;
        let add_primary = |store: &Store, projected: &str, actor: &str| -> Result<i64> {
            store.db.execute(
                "INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version,route_actor)
                 VALUES('route_entered','server',?,?,1,?)",
                params![projected, WorkflowStateId::IMPLEMENT.as_str(), actor],
            )?;
            Ok(store.db.last_insert_rowid())
        };
        add_primary(&store, &sibling, agent_work::ACTOR_NAME)?;
        let own_sequence = add_primary(&store, &local, agent_work::ACTOR_NAME)?;
        add_related(&store, own_sequence, &sibling)?;
        let replay_end = add_primary(&store, &local, "another_actor")?;

        let opened = store.open_actor_activity("sk-she-test", false, None, None)?;
        assert_eq!(opened.high_water, replay_end);
        let window = store.activity_page_end(after, Some(opened.high_water))?;
        assert_eq!(window, boundary);
        let skipped = store.actor_activity_page(&opened, after, window, None, None, None)?;
        assert!(skipped.events.is_empty());
        assert_eq!(skipped.through, after);
        assert!(skipped.more.is_some());
        let continued =
            store.actor_activity_page(&opened, after, window, skipped.more, None, None)?;
        assert_eq!(continued.through, boundary);
        assert!(continued.more.is_none());
        assert_eq!(continued.events.len(), 1);
        let continued_events = serde_json::to_value(&continued.events)?;
        assert_eq!(continued_events[0]["issue_id"], local);
        assert_eq!(continued_events[0]["sequence"], boundary);
        assert_eq!(continued_events[0]["membership"], "updated");

        // Reopen from a committed checkpoint, then follow a new live event.
        let resumed = store.open_actor_activity("sk-she-test", false, None, None)?;
        let replay = store.actor_activity_page(
            &resumed,
            continued.through,
            resumed.high_water,
            None,
            None,
            None,
        )?;
        assert_eq!(replay.through, replay_end);
        assert!(replay.more.is_none());
        assert_eq!(replay.events.len(), 1);
        let replay_events = serde_json::to_value(&replay.events)?;
        assert_eq!(replay_events[0]["issue_id"], local);
        assert_eq!(replay_events[0]["sequence"], own_sequence);

        let sibling_tail = add_primary(&store, &sibling, agent_work::ACTOR_NAME)?;
        add_related(&store, sibling_tail, &local)?;
        let local_tail = add_primary(&store, &local, agent_work::ACTOR_NAME)?;
        let tail_end = store.activity_page_end(replay.through, None)?;
        let tail =
            store.actor_activity_page(&resumed, replay.through, tail_end, None, None, None)?;
        assert_eq!(tail.through, local_tail);
        assert!(tail.more.is_none());
        assert_eq!(tail.events.len(), 2);
        let tail_events = serde_json::to_value(&tail.events)?;
        assert!(
            tail_events
                .as_array()
                .unwrap()
                .iter()
                .all(|event| event["issue_id"] == local)
        );
        assert_eq!(tail_events[0]["sequence"], sibling_tail);
        assert_eq!(tail_events[1]["sequence"], local_tail);
        Ok(())
    }

    #[test]
    fn qualified_candidate_seek_skips_unrelated_actor_routes() -> anyhow::Result<()> {
        let db = schema_reference()?;
        db.execute_batch(
            "INSERT INTO issues(id,number,task) VALUES('desired',1,'desired');
             INSERT INTO agent_routes
             SELECT i.id,i.version,i.state_entry_version,i.project_id,i.workflow_id,i.workflow_state,
                    2,1,i.id,'external_actor','ci',NULL FROM issues i WHERE i.id='desired';"
        )?;
        let steps = || -> anyhow::Result<i32> {
            let mut query = db.prepare(&format!(
                "{QUALIFIED_CANDIDATES} SELECT count(*) FROM candidates"
            ))?;
            assert_eq!(
                query.query_row(params!["default", "ci", QUALIFIED_ROUTE_LIMIT + 1], |r| {
                    r.get::<_, usize>(0)
                })?,
                1
            );
            Ok(query.get_status(StatementStatus::VmStep))
        };
        let before = steps()?;
        db.execute_batch(
            "WITH RECURSIVE n(i) AS (VALUES(2) UNION ALL SELECT i+1 FROM n WHERE i<10000)
             INSERT INTO issues(id,number,task) SELECT printf('other-%d',i),i,'other' FROM n;
             INSERT INTO agent_routes
             SELECT i.id,i.version,i.state_entry_version,i.project_id,i.workflow_id,i.workflow_state,
                    2,1,i.id,'external_actor','review',NULL FROM issues i WHERE i.id<>'desired';"
        )?;
        let after = steps()?;
        assert!(
            after <= before + 32,
            "unrelated routes expanded seek work: {before} to {after}"
        );
        Ok(())
    }

    #[test]
    fn related_projection_seek_stays_bounded_inside_a_large_sequence() -> anyhow::Result<()> {
        let db = schema_reference()?;
        db.execute_batch(
            "WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<10000)
             INSERT INTO issues(number,id,task) SELECT n,printf('fixture-%05d',n),'fixture' FROM ids;
             INSERT INTO activity(sequence,kind,actor,issue_id,workflow_state,issue_version)
             VALUES(10,'issue_transitioned','user','fixture-00001','done',2);
             INSERT INTO activity_related(sequence,issue_id,kind,workflow_state,issue_version)
             SELECT 10,id,'blocker_completed','implement',2 FROM issues;",
        )?;
        let steps = |sql: &str, after: &str| -> anyhow::Result<i32> {
            let mut query = db.prepare(sql)?;
            let mut rows = query.query(params![
                10,
                10,
                after,
                10,
                PAGE_LIMIT + 1,
                "fixture-grant",
                "default"
            ])?;
            let mut count = 0;
            while rows.next()?.is_some() {
                count += 1;
            }
            assert_eq!(count, PAGE_LIMIT + 1);
            drop(rows);
            Ok(query.get_status(StatementStatus::VmStep))
        };
        let early = steps(ACTIVITY_SQL, "fixture-00002")?;
        let late = steps(ACTIVITY_SQL, "fixture-09500")?;
        assert!(
            late <= early + 100,
            "late seek took {late} VM steps, early seek took {early}"
        );
        db.execute_batch("DROP INDEX actor_activity_sequence")?;
        let scan = steps(
            &ACTIVITY_SQL.replace(" INDEXED BY actor_activity_sequence", ""),
            "fixture-09500",
        )?;
        assert!(
            scan > late * 10,
            "unindexed seek took {scan} VM steps, indexed seek took {late}"
        );
        eprintln!("activity query VM steps: early {early}, late {late}, unindexed {scan}");
        Ok(())
    }
}
