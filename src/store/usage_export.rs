use super::*;
use crate::usage_export::ExportUsage;
use serde::Serialize;

const PAGE_ROWS: usize = 32;

// Split the range so SQLite seeks within equal timestamps and event sequences.
// A tuple comparison alone can scan the skipped prefix of a large group.
const PAGE_SQL: &str = "
    WITH same_event AS MATERIALIZED (
        SELECT id,settlement_timestamp,settlement_sequence
        FROM runs INDEXED BY usage_settlement_time
        WHERE agent_project=?7 AND runner_user=?8 AND issue_id IS NULL AND settlement_sequence IS NOT NULL
          AND settlement_timestamp=?1 AND settlement_sequence=?2 AND id>?3
        ORDER BY id LIMIT ?6
    ), same_time AS MATERIALIZED (
        SELECT id,settlement_timestamp,settlement_sequence
        FROM runs INDEXED BY usage_settlement_time
        WHERE agent_project=?7 AND runner_user=?8 AND issue_id IS NULL AND settlement_sequence IS NOT NULL
          AND settlement_timestamp=?1 AND settlement_sequence>?2 AND settlement_sequence<=?5
        ORDER BY settlement_sequence,id LIMIT (?6 - (SELECT count(*) FROM same_event))
    ), later AS MATERIALIZED (
        SELECT id,settlement_timestamp,settlement_sequence
        FROM runs INDEXED BY usage_settlement_time
        WHERE agent_project=?7 AND runner_user=?8 AND issue_id IS NULL AND settlement_sequence IS NOT NULL
          AND settlement_timestamp>?1 AND settlement_timestamp<?4 AND settlement_sequence<=?5
        ORDER BY settlement_timestamp,settlement_sequence,id
        LIMIT (?6 - (SELECT count(*) FROM same_event) - (SELECT count(*) FROM same_time))
    ), page AS (
        SELECT * FROM same_event UNION ALL SELECT * FROM same_time UNION ALL SELECT * FROM later
    )
    SELECT page.settlement_sequence,page.settlement_timestamp,r.id,
           json_extract(r.receipt,'$.outcome'),r.recovery,json_extract(r.receipt,'$.usage')
    FROM page JOIN runs r ON r.id=page.id
    ORDER BY page.settlement_timestamp,page.settlement_sequence,page.id";

struct Position {
    timestamp: i64,
    sequence: i64,
    run_id: String,
}

#[derive(Serialize, ts_rs::TS)]
pub(crate) struct UsagePage {
    items: Vec<SettledRun>,
    next_cursor: Option<String>,
}

#[derive(Serialize, ts_rs::TS)]
struct SettledRun {
    usage_scope: &'static str,
    run_id: String,
    settled_at: i64,
    outcome: Option<String>,
    recovery: Option<String>,
    usage: Option<Value>,
}

pub(super) fn decode_usage(receipt_usage: Option<&str>) -> Result<Option<Value>> {
    Ok(receipt_usage.map(serde_json::from_str).transpose()?)
}

impl Store {
    pub(crate) fn usage_page(
        &self,
        key: &str,
        project: Option<&str>,
        query: Result<ExportUsage>,
    ) -> Result<UsagePage> {
        let (project, principal) = self.work_project(key, project)?;
        self.project_usage_page(project, principal.id(), query?)
    }

    fn project_usage_page(
        &self,
        project: &str,
        user: &str,
        query: ExportUsage,
    ) -> Result<UsagePage> {
        if query.since >= query.until {
            return Err(Error::Invalid("usage export requires since before until"));
        }
        let high = activity::high_water(&self.db)?;
        let (after, through) = match query.cursor.as_deref() {
            Some(cursor) => read_cursor(&self.db, project, user, cursor, &query, high)?,
            None => (
                Position {
                    timestamp: query.since,
                    sequence: 0,
                    run_id: String::new(),
                },
                high,
            ),
        };
        let mut statement = self.db.prepare(PAGE_SQL)?;
        let mut rows = statement.query(params![
            after.timestamp,
            after.sequence,
            after.run_id,
            query.until,
            through,
            PAGE_ROWS + 1,
            project,
            user,
        ])?;
        let mut page = UsagePage {
            items: Vec::new(),
            next_cursor: None,
        };
        let mut last = after;
        for examined in 0..=PAGE_ROWS {
            let Some(row) = rows.next()? else { break };
            if examined == PAGE_ROWS {
                page.next_cursor = Some(format!(
                    "{project}.{}.{}.{}.{through}.{}.{}",
                    last.timestamp, last.sequence, last.run_id, query.since, query.until
                ));
                break;
            }
            last = Position {
                timestamp: row.get(1)?,
                sequence: row.get(0)?,
                run_id: row.get(2)?,
            };
            let usage: Option<String> = row.get(5)?;
            page.items.push(SettledRun {
                run_id: last.run_id.clone(),
                usage_scope: "agent_run",
                settled_at: last.timestamp,
                outcome: row.get(3)?,
                recovery: row.get(4)?,
                usage: decode_usage(usage.as_deref())?,
            });
        }
        Ok(page)
    }
}

fn read_cursor(
    db: &Connection,
    project: &str,
    user: &str,
    cursor: &str,
    query: &ExportUsage,
    high: i64,
) -> Result<(Position, i64)> {
    let invalid = Error::Invalid("invalid usage export cursor for this project and time window");
    let Some(cursor) = cursor
        .strip_prefix(project)
        .and_then(|tail| tail.strip_prefix('.'))
    else {
        return Err(invalid);
    };
    if cursor.len() > 141 {
        return Err(invalid);
    }
    let parts: Vec<_> = cursor.split('.').collect();
    let [time, after, run, through, since, until] = parts.as_slice() else {
        return Err(invalid);
    };
    let (Ok(time), Ok(after), Ok(run), Ok(through), Ok(since), Ok(until)) = (
        time.parse::<i64>(),
        after.parse::<i64>(),
        Uuid::parse_str(run),
        through.parse::<i64>(),
        since.parse::<i64>(),
        until.parse::<i64>(),
    ) else {
        return Err(invalid);
    };
    if after <= 0
        || after > through
        || through > high
        || time < query.since
        || time >= query.until
        || since != query.since
        || until != query.until
    {
        return Err(invalid);
    }
    let run_id = run.to_string();
    let anchor: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runs WHERE id=? AND agent_project=? AND runner_user=? AND issue_id IS NULL
                       AND settlement_timestamp=? AND settlement_sequence=?)",
        params![run_id, project, user, time, after],
        |row| row.get(0),
    )?;
    if !anchor {
        return Err(invalid);
    }
    Ok((
        Position {
            timestamp: time,
            sequence: after,
            run_id,
        },
        through,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::StatementStatus;

    #[test]
    fn export_binds_the_cursor_and_anchor_to_the_project() {
        let fixture = super::super::recovery_tests::Fixture::new();
        let store = fixture.open();
        let default = agent_work::PROJECT;
        store.db.execute(
            "INSERT INTO projects(id,name,default_workflow_id) SELECT 'sibling','sibling',default_workflow_id FROM projects WHERE id=?",
            [default],
        ).unwrap();
        let insert = |project, offset, size| {
            store.db.execute(
                "WITH RECURSIVE numbers(n) AS (
                     SELECT 1 UNION ALL SELECT n+1 FROM numbers WHERE n<?3
                 )
                 INSERT INTO runs(id,agent_launch_request,agent_workflow,agent_state,agent_project,runner,seed_id,launch,
                     assignment_deadline,recovery,settlement_timestamp,settlement_sequence)
                 SELECT printf('00000000-0000-4000-8000-%012d',n+?2),printf('request-%d',n+?2),
                     h.id,d.initial,p.id,(SELECT id FROM runners),(SELECT seed_id FROM runners),'{}',0,'launch_timeout',100,n+?2
                 FROM numbers CROSS JOIN projects p
                 JOIN workflow_heads h ON h.id=p.default_workflow_id
                 JOIN workflow_definitions d ON d.revision=h.revision WHERE p.id=?1",
                params![project, offset, size],
            ).unwrap();
            store
                .db
                .execute(
                    "INSERT INTO activity(sequence,timestamp,kind,actor,run_id)
                 SELECT settlement_sequence,settlement_timestamp,'run_finished','server',id
                 FROM runs WHERE agent_project=?1 AND settlement_sequence>?2",
                    params![project, offset],
                )
                .unwrap();
        };
        insert(default, 50, 33);
        insert("sibling", 100, 33);

        let query = |cursor: Option<&str>| ExportUsage {
            since: 100,
            until: 110,
            cursor: cursor.map(str::to_owned),
        };
        let first = store
            .usage_page("test-user", None, Ok(query(None)))
            .unwrap();
        let foreign = store
            .usage_page("test-user", Some("sibling"), Ok(query(None)))
            .unwrap();
        let anchor = first.next_cursor.as_deref().unwrap();
        let foreign = foreign.next_cursor.as_deref().unwrap();
        let unscoped = anchor.split_once('.').unwrap().1;
        let relabeled = foreign.replacen("sibling.", &format!("{default}."), 1);
        let wrong_time = anchor.replacen(".100.", ".101.", 1);
        for cursor in [foreign, &relabeled, unscoped, &wrong_time] {
            assert!(matches!(
                store.usage_page("test-user", None, Ok(query(Some(cursor)))),
                Err(Error::Invalid(_))
            ));
        }
        assert!(matches!(
            store.usage_page("test-user", Some("sibling"), Ok(query(Some(anchor)))),
            Err(Error::Invalid(_))
        ));
        assert_eq!(first.items.len(), PAGE_ROWS);
        assert_eq!(
            first.items[0].run_id,
            "00000000-0000-4000-8000-000000000051"
        );
        let tail = store
            .usage_page("test-user", None, Ok(query(Some(anchor))))
            .unwrap();
        assert_eq!(tail.items.len(), 1);
        assert_eq!(tail.items[0].run_id, "00000000-0000-4000-8000-000000000083");
        assert!(tail.next_cursor.is_none());
        insert(default, 150, 1);
        let continued = store
            .usage_page("test-user", None, Ok(query(Some(anchor))))
            .unwrap();
        assert_eq!(
            serde_json::to_value(continued).unwrap(),
            serde_json::to_value(tail).unwrap()
        );
        let fresh = store
            .usage_page("test-user", None, Ok(query(None)))
            .unwrap();
        let fresh_tail = store
            .usage_page("test-user", None, Ok(query(fresh.next_cursor.as_deref())))
            .unwrap();
        assert_eq!(fresh_tail.items.len(), 2);
        assert_eq!(
            fresh_tail.items[1].run_id,
            "00000000-0000-4000-8000-000000000151"
        );
    }

    #[test]
    fn indexed_usage_pages_skip_old_activity_and_seek_through_timestamp_ties() {
        let db = schema_reference().unwrap();
        let keys = Keys::server(&"ab".repeat(32), "test-user").unwrap();
        runner_registry::fixture(&db, &keys, "test-runner").unwrap();
        db.execute_batch(
            "INSERT INTO issues(number,id,task) VALUES(1,'issue','fixture');
             WITH RECURSIVE numbers(n) AS (
                 SELECT 1 UNION ALL SELECT n+1 FROM numbers WHERE n<50001
             )
             INSERT INTO runs(id,agent_launch_request,agent_workflow,agent_state,agent_project,runner,seed_id,launch,
                 assignment_deadline,recovery,settlement_timestamp,settlement_sequence)
             SELECT printf('run-%05d',n),printf('request-%05d',n),p.default_workflow_id,d.initial,p.id,
                 (SELECT id FROM runners),(SELECT seed_id FROM runners),'{}',0,'launch_timeout',
                 CASE WHEN n<=50000 THEN 100 ELSE 1000 END,
                 CASE WHEN n<=25000 THEN 3 WHEN n=50001 THEN 100003 ELSE n+2 END
             FROM numbers CROSS JOIN projects p
             JOIN workflow_heads h ON h.id=p.default_workflow_id
             JOIN workflow_definitions d ON (d.workflow_id,d.revision)=(h.id,h.revision);
             WITH RECURSIVE numbers(n) AS (
                 SELECT 1 UNION ALL SELECT n+1 FROM numbers WHERE n<100001
             )
             INSERT INTO activity(sequence,timestamp,kind,actor,issue_id,run_id)
             SELECT n+2,CASE WHEN n<=50000 THEN 100 ELSE 1000 END,
                 CASE WHEN n<=50000 OR n=100001 THEN 'run_finished' ELSE 'log_appended' END,
                 'server',NULL,printf('run-%05d',min(n,50001))
             FROM numbers;
             INSERT INTO runs(id,issue_id,runner,seed_id,launch,assignment_deadline,recovery,
                 settlement_timestamp,settlement_sequence)
             VALUES ('run-00041-legacy','issue',(SELECT id FROM runners),(SELECT seed_id FROM runners),'{}',0,'launch_timeout',100,3),
                    ('run-25002-legacy','issue',(SELECT id FROM runners),(SELECT seed_id FROM runners),'{}',0,'launch_timeout',100,25004),
                    ('run-50001-legacy','issue',(SELECT id FROM runners),(SELECT seed_id FROM runners),'{}',0,'launch_timeout',1000,100003)",
        )
        .unwrap();
        db.execute_batch(
            "INSERT INTO projects(id,name,default_workflow_id) SELECT 'sibling','sibling',default_workflow_id FROM projects;
             INSERT INTO runs(id,agent_launch_request,agent_workflow,agent_state,agent_project,runner,seed_id,launch,
                 assignment_deadline,recovery,settlement_timestamp,settlement_sequence)
             SELECT id||'-sibling',agent_launch_request||'-sibling',agent_workflow,agent_state,'sibling',runner,seed_id,launch,
                 assignment_deadline,recovery,
                 CASE WHEN settlement_sequence IN (3,100003) THEN settlement_timestamp ELSE 999 END,
                 settlement_sequence
             FROM runs WHERE issue_id IS NULL",
        ).unwrap();
        let plan_sql = format!("EXPLAIN QUERY PLAN {PAGE_SQL}");
        let plan = db
            .prepare(&plan_sql)
            .unwrap()
            .query_map(
                params![
                    1000,
                    0,
                    "",
                    1001,
                    100003,
                    PAGE_ROWS + 1,
                    agent_work::PROJECT,
                    "user",
                ],
                |row| row.get::<_, String>(3),
            )
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(plan.iter().any(|line| line.contains("id>?")), "{plan:?}");
        assert_eq!(
            plan.iter()
                .filter(|line| line.contains(
                    "SEARCH runs USING COVERING INDEX usage_settlement_time (agent_project=?"
                ))
                .count(),
            3,
            "{plan:?}"
        );
        eprintln!("Usage export query plan: {plan:?}");
        let check = |time, sequence, run_id: &str, until, first: i64, count: i64| {
            let mut statement = db.prepare(PAGE_SQL).unwrap();
            let mut rows = statement
                .query(params![
                    time,
                    sequence,
                    run_id,
                    until,
                    100003,
                    PAGE_ROWS + 1,
                    agent_work::PROJECT,
                    "user",
                ])
                .unwrap();
            for number in first..first + count {
                let row = rows.next().unwrap().unwrap();
                assert_eq!(row.get::<_, String>(2).unwrap(), format!("run-{number:05}"));
            }
            assert!(rows.next().unwrap().is_none());
            drop(rows);
            statement.get_status(StatementStatus::VmStep)
        };
        let empty = check(998, 0, "", 1000, 50_001, 0);
        let thin = check(1000, 0, "", 1001, 50_001, 1);
        let same_event = [40, 24_000].map(|n| {
            check(
                100,
                3,
                &format!("run-{n:05}"),
                101,
                n + 1,
                PAGE_ROWS as i64 + 1,
            )
        });
        let same_time = [25_001, 49_000].map(|n| {
            check(
                100,
                n + 2,
                &format!("run-{n:05}"),
                101,
                n + 1,
                PAGE_ROWS as i64 + 1,
            )
        });
        eprintln!(
            "Usage export VM steps. Empty {empty}, thin {thin}, same event {same_event:?}, same time {same_time:?}"
        );
        assert!(empty < 250 && thin < 400, "empty {empty}, thin {thin}");
        for [near, far] in [same_event, same_time] {
            assert!(near < 5_000 && far < 5_000 && near.abs_diff(far) <= 32);
        }
    }
}
