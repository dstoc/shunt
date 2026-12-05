//! Activity discovery for the configured external:tracer actor.
use super::*;
use serde::Serialize;
use shunt::activity::{ACTOR_SNAPSHOT_LIMIT_CONFLICT, Membership};

const SNAPSHOT_LIMIT: usize = 128;
const PAGE_LIMIT: usize = 64;

pub(crate) struct ActorActivity {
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
               definition_revision,route_actor
        FROM activity WHERE sequence>?1 AND sequence<=?4 AND issue_id IS NOT NULL
        ORDER BY sequence LIMIT ?5
    ), related_rows AS (
        SELECT r.sequence,1 AS related,r.issue_id,a.timestamp,r.kind,r.workflow_state,
               NULL AS from_state,r.issue_version,r.definition_revision,target.route_actor
        FROM activity_related r INDEXED BY actor_activity_sequence
        JOIN activity a ON a.sequence=r.sequence AND a.issue_id IS NOT NULL
        LEFT JOIN route_activity_related target ON (target.issue_id,target.sequence)=(r.issue_id,r.sequence)
        WHERE (r.sequence,r.issue_id)>(?2,?3) AND r.sequence<=?4
        ORDER BY r.sequence,r.issue_id LIMIT ?5
    ), page AS (
        SELECT * FROM primary_rows UNION ALL SELECT * FROM related_rows
        ORDER BY sequence,related,issue_id LIMIT ?5
    )
    SELECT page.*,i.project_id FROM page
    LEFT JOIN issues i ON i.id=page.issue_id
    ORDER BY page.sequence,page.related,page.issue_id";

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
                "SELECT r.issue_id,r.revision,r.workflow_state,r.state_entry_version,r.version
                 FROM current_actor_routes r JOIN issues i ON i.id=r.issue_id
                 WHERE r.route_actor=?3 AND (?1 IS NULL OR r.workflow_state=?1)
                   AND i.strikes<?4
                 ORDER BY r.number LIMIT ?2",
            )?;
            let mut rows = query.query(params![
                state.as_ref().map(WorkflowStateId::as_str),
                SNAPSHOT_LIMIT + 1,
                agent_work::ACTOR_NAME,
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
            // Advance the raw position even when the projection is out of scope.
            let Some(issue_id) = issue_id else { continue };
            let project: Option<String> = row.get(10)?;
            if project.as_deref() != Some(agent_work::PROJECT) {
                continue;
            }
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

    #[test]
    fn actor_replay_and_tail_skip_foreign_projections_without_losing_position() -> anyhow::Result<()>
    {
        use super::super::recovery_tests::{Fixture, issue};

        let fixture = Fixture::new();
        let mut store = fixture.open();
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
                "INSERT INTO route_activity_related(issue_id,sequence,route_actor) VALUES(?,?,?)",
                params![projected, sequence, agent_work::ACTOR_NAME],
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
            let mut rows = query.query(params![10, 10, after, 10, PAGE_LIMIT + 1])?;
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
