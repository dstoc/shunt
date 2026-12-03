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
        WHERE settlement_timestamp=?1 AND settlement_sequence=?2 AND id>?3
        ORDER BY id LIMIT ?6
    ), same_time AS MATERIALIZED (
        SELECT id,settlement_timestamp,settlement_sequence
        FROM runs INDEXED BY usage_settlement_time
        WHERE settlement_timestamp=?1 AND settlement_sequence>?2 AND settlement_sequence<=?5
        ORDER BY settlement_sequence,id LIMIT (?6 - (SELECT count(*) FROM same_event))
    ), later AS MATERIALIZED (
        SELECT id,settlement_timestamp,settlement_sequence
        FROM runs INDEXED BY usage_settlement_time
        WHERE settlement_timestamp>?1 AND settlement_timestamp<?4 AND settlement_sequence<=?5
        ORDER BY settlement_timestamp,settlement_sequence,id
        LIMIT (?6 - (SELECT count(*) FROM same_event) - (SELECT count(*) FROM same_time))
    ), page AS (
        SELECT * FROM same_event UNION ALL SELECT * FROM same_time UNION ALL SELECT * FROM later
    )
    SELECT page.settlement_sequence,page.settlement_timestamp,r.id,r.issue_id,
           json_extract(r.receipt,'$.outcome'),r.recovery,json_extract(r.receipt,'$.usage')
    FROM page JOIN runs r ON r.id=page.id
    ORDER BY page.settlement_timestamp,page.settlement_sequence,page.id";

struct Position {
    timestamp: i64,
    sequence: i64,
    run_id: String,
}

#[derive(Serialize)]
pub(crate) struct UsagePage {
    items: Vec<SettledAttempt>,
    next_cursor: Option<String>,
}

#[derive(Serialize)]
struct SettledAttempt {
    issue_id: String,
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
    pub(crate) fn usage_page(&self, key: &str, query: Result<ExportUsage>) -> Result<UsagePage> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        let query = query?;
        if query.since >= query.until {
            return Err(Error::Invalid("usage export requires since before until"));
        }
        let high: i64 = self.db.query_row(
            "SELECT coalesce(max(sequence),0) FROM activity",
            [],
            |row| row.get(0),
        )?;
        let (after, through) = match query.cursor.as_deref() {
            Some(cursor) => read_cursor(cursor, &query, high)?,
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
            PAGE_ROWS + 1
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
                    "{}.{}.{}.{through}.{}.{}",
                    last.timestamp, last.sequence, last.run_id, query.since, query.until
                ));
                break;
            }
            last = Position {
                timestamp: row.get(1)?,
                sequence: row.get(0)?,
                run_id: row.get(2)?,
            };
            let usage: Option<String> = row.get(6)?;
            page.items.push(SettledAttempt {
                run_id: last.run_id.clone(),
                issue_id: row.get(3)?,
                settled_at: last.timestamp,
                outcome: row.get(4)?,
                recovery: row.get(5)?,
                usage: decode_usage(usage.as_deref())?,
            });
        }
        Ok(page)
    }
}

fn read_cursor(cursor: &str, query: &ExportUsage, high: i64) -> Result<(Position, i64)> {
    let invalid = Error::Invalid("invalid usage export cursor for this time window");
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
    Ok((
        Position {
            timestamp: time,
            sequence: after,
            run_id: run.to_string(),
        },
        through,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::StatementStatus;

    #[test]
    fn migration_keeps_each_related_settlement_at_the_shared_sequence() -> anyhow::Result<()> {
        let mut db = previous_schema_reference(15)?;
        db.execute_batch(
            "INSERT INTO issues(id,task) VALUES('parent','parent'),('first','a'),('second','b');
             INSERT INTO runs(id,issue_id,runner,seed_id,launch,assignment_deadline,recovery)
             VALUES('a','first','runner-a','seed','{}',0,'blocked_before_start'),
                   ('b','second','runner-b','seed','{}',0,'blocked_before_start'),
                   ('c','first','runner-a','seed','{}',0,'blocked_before_start'),
                   ('d','second','runner-b','seed','{}',0,'duplicate_before_start');
             INSERT INTO activity(sequence,timestamp,kind,actor,issue_id)
             VALUES(9,30,'issue_created','user','parent'),(10,30,'duplicate_changed','user','parent');
             INSERT INTO activity_related(sequence,issue_id,kind,workflow_state,issue_version,run_id)
             VALUES(9,'first','blocking_relations_added','implement',2,'a'),
                   (9,'second','blocking_relations_added','implement',2,'b'),
                   (10,'first','blocker_resolution_changed','implement',3,'c'),
                   (10,'second','duplicate_changed','implement',3,'d');",
        )?;
        let tx = db.transaction()?;
        migrate_schema(&tx)?;
        tx.commit()?;
        let mut statement = db.prepare(PAGE_SQL)?;
        let mut page = |sequence, id| {
            statement
                .query_row(params![30, sequence, id, 31, 10, 1], |row| {
                    row.get::<_, String>(2)
                })
                .optional()
        };
        for (sequence, after, next) in [
            (0, "", Some("a")),
            (9, "a", Some("b")),
            (9, "b", Some("c")),
            (10, "c", Some("d")),
            (10, "d", None),
        ] {
            assert_eq!(page(sequence, after)?.as_deref(), next);
        }
        Ok(())
    }

    #[test]
    fn migration_rejects_missing_or_ambiguous_terminal_events() -> anyhow::Result<()> {
        let mut db = previous_schema_reference(15)?;
        db.execute_batch(
            "INSERT INTO issues(id,task) VALUES('issue','fixture');
             INSERT INTO runs(id,issue_id,runner,seed_id,launch,assignment_deadline,recovery)
             VALUES('run','issue','runner','seed','{}',0,'blocked_before_start');",
        )?;
        for events in [
            "",
            "INSERT INTO activity(kind,actor,issue_id,run_id)
            VALUES('run_blocked_before_start','user','issue','run'),
                  ('duplicate_changed','user','issue','run');",
        ] {
            db.execute_batch(events)?;
            let tx = db.transaction()?;
            let error = migrate_schema(&tx).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("unambiguous terminal activity event")
            );
            tx.rollback()?;
            assert_eq!(
                db.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
                15
            );
            assert!(!db.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('runs')
                     WHERE name='settlement_sequence')",
                [],
                |row| row.get::<_, bool>(0)
            )?);
        }
        Ok(())
    }

    #[test]
    fn indexed_usage_pages_skip_old_activity_and_seek_through_timestamp_ties() {
        let db = schema_reference().unwrap();
        db.execute_batch(
            "INSERT INTO issues(id,task) VALUES('issue','fixture');
             WITH RECURSIVE numbers(n) AS (
                 SELECT 1 UNION ALL SELECT n+1 FROM numbers WHERE n<50001
             )
             INSERT INTO runs(id,issue_id,runner,seed_id,launch,assignment_deadline,recovery,
                 settlement_timestamp,settlement_sequence)
             SELECT printf('run-%05d',n),'issue','runner','fixture','{}',0,'launch_timeout',
                 CASE WHEN n<=50000 THEN 100 ELSE 1000 END,
                 CASE WHEN n<=25000 THEN 1 WHEN n=50001 THEN 100001 ELSE n END
             FROM numbers;
             WITH RECURSIVE numbers(n) AS (
                 SELECT 1 UNION ALL SELECT n+1 FROM numbers WHERE n<100001
             )
             INSERT INTO activity(sequence,timestamp,kind,actor,issue_id,run_id)
             SELECT n,CASE WHEN n<=50000 THEN 100 ELSE 1000 END,
                 CASE WHEN n<=50000 OR n=100001 THEN 'run_finished' ELSE 'log_appended' END,
                 'server','issue',printf('run-%05d',min(n,50001))
             FROM numbers",
        )
        .unwrap();
        let plan_sql = format!("EXPLAIN QUERY PLAN {PAGE_SQL}");
        let plan = db
            .prepare(&plan_sql)
            .unwrap()
            .query_map(params![1000, 0, "", 1001, 100001, PAGE_ROWS + 1], |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(plan.iter().any(|line| line.contains("id>?")), "{plan:?}");
        assert_eq!(
            plan.iter()
                .filter(
                    |line| line.contains("SEARCH runs USING COVERING INDEX usage_settlement_time")
                )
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
                    100001,
                    PAGE_ROWS + 1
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
        let empty = check(999, 0, "", 1000, 50_001, 0);
        let thin = check(1000, 0, "", 1001, 50_001, 1);
        let same_event = [40, 24_000].map(|n| {
            check(
                100,
                1,
                &format!("run-{n:05}"),
                101,
                n + 1,
                PAGE_ROWS as i64 + 1,
            )
        });
        let same_time = [25_001, 49_000].map(|n| {
            check(
                100,
                n,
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
