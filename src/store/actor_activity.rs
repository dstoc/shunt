//! Activity discovery for the configured external:tracer actor.
use super::*;
use shunt::activity::{ACTOR_SNAPSHOT_LIMIT_CONFLICT, Membership, project_membership};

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
               definition_revision
        FROM activity WHERE sequence>?1 AND sequence<=?4 ORDER BY sequence LIMIT ?5
    ), related_rows AS (
        SELECT r.sequence,1 AS related,r.issue_id,a.timestamp,r.kind,r.workflow_state,
               NULL AS from_state,r.issue_version,r.definition_revision
        FROM activity_related r INDEXED BY actor_activity_sequence
        JOIN activity a ON a.sequence=r.sequence
        WHERE (r.sequence,r.issue_id)>(?2,?3) AND r.sequence<=?4
        ORDER BY r.sequence,r.issue_id LIMIT ?5
    ), page AS (
        SELECT * FROM primary_rows UNION ALL SELECT * FROM related_rows
        ORDER BY sequence,related,issue_id LIMIT ?5
    )
    SELECT * FROM page ORDER BY sequence,related,issue_id";

// Queue membership requires an assigned wait state. External authority on an
// ordinary Work action alone does not assign that state to the actor.
const TARGETS: &str = "
    SELECT s.revision,s.id AS source FROM workflow_states s
    WHERE s.kind='external_wait' AND EXISTS (
        SELECT 1 FROM workflow_edges e
        WHERE e.revision=s.revision AND e.source=s.id AND e.external=1
    )";

pub(crate) fn verify_pinned_provenance(db: &Connection) -> anyhow::Result<()> {
    // In schema 21 an issue has never changed definitions, so its pin is
    // also the expected provenance for each historical projection of it.
    let consistent: bool = db.query_row(
        "SELECT NOT EXISTS(
             SELECT 1 FROM activity a LEFT JOIN issues i ON i.id=a.issue_id
             LEFT JOIN workflow_definitions d ON d.revision=i.workflow_revision
             WHERE d.revision IS NULL OR a.definition_revision IS NOT d.revision
                 OR (a.workflow_revision IS NOT NULL AND a.workflow_revision IS NOT d.revision))
         AND NOT EXISTS(
             SELECT 1 FROM activity_related a LEFT JOIN issues i ON i.id=a.issue_id
             LEFT JOIN workflow_definitions d ON d.revision=i.workflow_revision
             WHERE d.revision IS NULL OR a.definition_revision IS NOT d.revision)",
        [],
        |row| row.get(0),
    )?;
    anyhow::ensure!(
        consistent,
        "missing or inconsistent workflow activity provenance"
    );
    Ok(())
}

pub(crate) fn verify_provenance(db: &Connection) -> anyhow::Result<()> {
    let consistent: bool = db.query_row(
        "SELECT NOT EXISTS(
             SELECT 1 FROM activity a JOIN issues i ON i.id=a.issue_id
             LEFT JOIN workflow_definitions d ON d.revision=a.definition_revision
             WHERE d.workflow_id IS NOT i.workflow_id
                 OR (a.workflow_revision IS NOT NULL AND a.workflow_revision IS NOT d.revision))
         AND NOT EXISTS(
             SELECT 1 FROM activity_related a JOIN issues i ON i.id=a.issue_id
             LEFT JOIN workflow_definitions d ON d.revision=a.definition_revision
             WHERE d.workflow_id IS NOT i.workflow_id)",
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
            let mut query = tx.prepare(&format!(
                "WITH targets AS ({TARGETS})
                 SELECT i.id,h.revision,i.workflow_state,i.state_entry_version,i.version
                 FROM targets t JOIN workflow_heads h ON h.revision=t.revision
                 CROSS JOIN issues i INDEXED BY actor_activity_issues
                 WHERE (i.workflow_id,i.workflow_state)=(h.id,t.source)
                   AND (?1 IS NULL OR t.source=?1)
                 LIMIT ?2"
            ))?;
            let mut rows = query.query(params![
                state.as_ref().map(WorkflowStateId::as_str),
                SNAPSHOT_LIMIT + 1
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
        let mut target = self.db.prepare(&format!(
            "SELECT EXISTS(SELECT 1 FROM ({TARGETS}) WHERE revision=? AND source=?)"
        ))?;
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
            let issue_id: String = row.get(2)?;
            last = Some(Position {
                sequence,
                related_issue: if related {
                    issue_id.clone()
                } else {
                    String::new()
                },
            });
            let timestamp: i64 = row.get(3)?;
            if since.is_some_and(|bound| timestamp < bound)
                || until.is_some_and(|bound| timestamp >= bound)
            {
                continue;
            }
            let kind: String = row.get(4)?;
            let state: Option<String> = row.get(5)?;
            let from_state: Option<String> = row.get(6)?;
            let revision: u32 = row.get(8)?;
            let mut matches = |state: Option<&str>| -> Result<bool> {
                let Some(state) = state else { return Ok(false) };
                if query
                    .state
                    .as_ref()
                    .is_some_and(|filter| filter.as_str() != state)
                {
                    return Ok(false);
                }
                Ok(target.query_row(params![revision, state], |r| r.get(0))?)
            };
            if kind == "issue_transitioned" && from_state.is_none() {
                return Err(Error::InvalidActivity);
            }
            let before = matches(match kind.as_str() {
                "issue_transitioned" => from_state.as_deref(),
                "proposal_approved" | "issue_created" | "issue_proposed" => None,
                _ => state.as_deref(),
            })?;
            let after = matches(state.as_deref())?;
            let Some(membership) = project_membership(&kind, before, after) else {
                continue;
            };
            if membership == Membership::Updated
                && query.kind.as_ref().is_some_and(|value| value != &kind)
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
