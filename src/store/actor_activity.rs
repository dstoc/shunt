//! Activity discovery for the configured external:tracer actor.
use super::*;
use shunt::activity::{ACTOR_SNAPSHOT_LIMIT_CONFLICT, Membership};

const SNAPSHOT_LIMIT: usize = 128;
const PAGE_LIMIT: usize = 64;

pub(crate) struct ActorActivity {
    pub high_water: i64,
    pub issues: Vec<Value>,
    pub state: Option<WorkflowStateId>,
    pub kind: Option<String>,
}

#[derive(Clone)]
pub(crate) struct Position {
    sequence: i64,
    related_issue: String,
}

pub(crate) struct ActorPage {
    pub events: Vec<Value>,
    pub through: i64,
    pub more: Option<Position>,
}

// Bound both input branches before matching membership. Seek related rows
// using the last projected issue rather than rescanning a large fanout.
const ACTIVITY_SQL: &str = "
    WITH primary_rows AS (
        SELECT sequence,0 AS related,issue_id,timestamp,kind,workflow_state,from_state,issue_version,
               definition_revision,route_actor
        FROM activity WHERE sequence>?1 AND sequence<=?4 AND issue_id IS NOT NULL
        ORDER BY sequence LIMIT ?5
    ), related_rows AS (
        SELECT r.sequence,1 AS related,r.issue_id,a.timestamp,r.kind,r.workflow_state,
               NULL AS from_state,r.issue_version,r.definition_revision,NULL AS route_actor
        FROM activity_related r INDEXED BY actor_activity_sequence
        JOIN activity a ON a.sequence=r.sequence AND a.issue_id IS NOT NULL
        WHERE (r.sequence,r.issue_id)>(?2,?3) AND r.sequence<=?4
        ORDER BY r.sequence,r.issue_id LIMIT ?5
    ), page AS (
        SELECT * FROM primary_rows UNION ALL SELECT * FROM related_rows
        ORDER BY sequence,related,issue_id LIMIT ?5
    )
    SELECT * FROM page ORDER BY sequence,related,issue_id";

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
             WHERE d.workflow_id IS NOT i.workflow_id
                 OR (a.workflow_revision IS NOT NULL AND a.workflow_revision IS NOT d.revision))
         AND NOT EXISTS(
             SELECT 1 FROM activity_related a JOIN issues i ON i.id=a.issue_id
             LEFT JOIN workflow_definitions d ON d.revision=a.definition_revision
             WHERE d.workflow_id IS NOT i.workflow_id)
         AND NOT EXISTS (
             SELECT 1 FROM activity_related r JOIN activity a ON a.sequence=r.sequence
             WHERE a.issue_id IS NULL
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
    pub(crate) fn open_actor_activity(
        &mut self,
        key: &str,
        snapshot: bool,
        state: Option<WorkflowStateId>,
        kind: Option<String>,
    ) -> Result<ActorActivity> {
        if !self.keys.external(key) {
            return Err(Error::Unauthorized);
        }
        let tx = self.db.transaction()?;
        let high_water = activity::high_water(&tx)?;
        let mut issues = Vec::new();
        if snapshot {
            let mut query = tx.prepare(
                "SELECT i.id,h.revision,i.workflow_state,i.state_entry_version,i.version
                 FROM agent_routes r JOIN issues i ON i.id=r.issue_id
                 JOIN workflow_heads h ON h.id=i.workflow_id JOIN routing_policy p ON p.singleton=1
                 WHERE p.source IS NOT NULL AND
                    (r.issue_version,r.state_entry_version,r.workflow_id,r.state_id,r.workflow_revision,r.policy_revision)
                    =(i.version,i.state_entry_version,i.workflow_id,i.workflow_state,h.revision,p.revision)
                    AND (r.outcome='any_actor' OR (r.outcome='external_actor' AND r.target=?3))
                    AND (?1 IS NULL OR i.workflow_state=?1)
                 ORDER BY i.number LIMIT ?2"
            )?;
            let mut rows = query.query(params![
                state.as_ref().map(WorkflowStateId::as_str),
                SNAPSHOT_LIMIT + 1,
                agent_work::ACTOR_NAME,
            ])?;
            while let Some(row) = rows.next()? {
                if issues.len() == SNAPSHOT_LIMIT {
                    return Err(Error::Conflict(ACTOR_SNAPSHOT_LIMIT_CONFLICT));
                }
                issues.push(json!({
                    "issue_id":row.get::<_,String>(0)?,
                    "workflow_revision":row.get::<_,u32>(1)?,
                    "workflow_state":row.get::<_,String>(2)?,
                    "state_entry_version":row.get::<_,i64>(3)?,
                    "version":row.get::<_,i64>(4)?
                }));
            }
        }
        tx.commit()?;
        Ok(ActorActivity {
            high_water,
            issues,
            state,
            kind,
        })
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
            PAGE_LIMIT + 1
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
            // Non-issue events consume cursor space without producing an issue projection.
            let Some(issue_id) = issue_id else { continue };
            let timestamp: i64 = row.get(3)?;
            if since.is_some_and(|bound| timestamp < bound)
                || until.is_some_and(|bound| timestamp >= bound)
            {
                continue;
            }
            let kind: String = row.get(4)?;
            let state: Option<String> = row.get(5)?;
            let actor: Option<String> = row.get(9)?;
            if actor.as_deref() != Some(agent_work::ACTOR_NAME)
                || query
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
                Membership::Exited => {
                    json!({"sequence":sequence,"issue_id":issue_id,"membership":membership})
                }
                _ => {
                    json!({"sequence":sequence,"timestamp":timestamp,"issue_id":issue_id,"kind":kind,
                    "workflow_revision":revision,"workflow_state":state,
                    "issue_version":row.get::<_,Option<i64>>(7)?,"membership":membership})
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

    #[test]
    fn related_projection_seek_stays_bounded_inside_a_large_sequence() -> anyhow::Result<()> {
        let db = schema_reference()?;
        db.execute_batch(
            "WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<10000)
             INSERT INTO issues(id,task) SELECT printf('fixture-%05d',n),'fixture' FROM ids;
             INSERT INTO activity(sequence,kind,actor,issue_id,workflow_state,issue_version)
             VALUES(1,'issue_transitioned','user','fixture-00001','done',2);
             INSERT INTO activity_related(sequence,issue_id,kind,workflow_state,issue_version)
             SELECT 1,id,'blocker_completed','implement',2 FROM issues;",
        )?;
        let steps = |sql: &str, after: &str| -> anyhow::Result<i32> {
            let mut query = db.prepare(sql)?;
            let mut rows = query.query(params![1, 1, after, 1, PAGE_LIMIT + 1])?;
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
