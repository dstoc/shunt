use super::*;
use crate::issue_edit::EditIssue;
use crate::issue_list::{IssueList, IssuePage, IssueSummary};

const PAGE_LIMIT: usize = 32;
const SCAN_LIMIT: usize = 128;

const ISSUE_LIST_SQL: &str = "SELECT number,i.id,task,version,h.revision,workflow_state,
            (?3 IS NULL OR instr(lower(task),lower(?3))>0)
            AND (?4 IS NULL OR workflow_state IS ?4)
            AND (?5 IS NULL OR h.revision=?5)
     FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id WHERE number BETWEEN ?1 AND ?2
     ORDER BY number LIMIT ?6";

impl Store {
    pub(crate) fn show_for_agent(
        &mut self,
        key: &str,
        (run, execution): (Uuid, Uuid),
        id: Uuid,
    ) -> Result<Value> {
        self.agent_transaction(run, key, execution, |tx, run| {
            let issue = id.to_string();
            require_agent_issue(tx, run, &issue)?;
            Ok(tx.query_row(
                "SELECT i.number,i.task,i.version,i.workflow_state,i.state_entry_version,h.revision,
                        EXISTS(SELECT 1 FROM claims c WHERE c.issue_id=i.id AND c.outcome IS NULL)
                 FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id WHERE i.id=?",
                [&issue],
                |row| Ok(json!({
                    "issue_id": id,
                    "number": row.get::<_, i64>(0)?,
                    "task": row.get::<_, String>(1)?,
                    "version": row.get::<_, i64>(2)?,
                    "workflow_state": row.get::<_, Option<String>>(3)?,
                    "state_entry_version": row.get::<_, Option<i64>>(4)?,
                    "workflow_revision": row.get::<_, i64>(5)?,
                    "claimed": row.get::<_, bool>(6)?,
                })),
            )?)
        })
    }

    pub(crate) fn resume_issue(&mut self, key: &str, id: Uuid, base_version: i64) -> Result<()> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        if base_version < 1 {
            return Err(Error::Invalid("expected a positive issue version"));
        }
        let tx = self.db.transaction()?;
        restore::allow_work(&tx)?;
        let issue = id.to_string();
        let version: i64 = tx
            .query_row("SELECT version FROM issues WHERE id=?", [&issue], |r| {
                r.get(0)
            })
            .optional()?
            .ok_or(Error::Missing)?;
        if version != base_version {
            return Err(Error::Conflict("stale issue version"));
        }
        let next = version
            .checked_add(1)
            .ok_or(Error::Conflict("issue version exhausted"))?;
        let changed = tx.execute(
            &format!(
                "UPDATE issues SET strikes=0,version=?2 WHERE id=?1 AND version=?3
                 AND EXISTS(SELECT 1 FROM issues i JOIN current_workflow_states s
                   ON (s.workflow_id,s.id)=(i.workflow_id,i.workflow_state)
                   WHERE i.id=?1 AND i.strikes>=?4 AND {})",
                agent_work::ACTIVE_UNHELD
            ),
            params![issue, next, base_version, STALL_LIMIT.get()],
        )?;
        if changed != 1 {
            return Err(Error::Conflict("only a parked issue can resume"));
        }
        event(&tx, "issue_retry_resumed", "user", &issue, None)?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn edit_issue(
        &mut self,
        key: &str,
        id: Uuid,
        edit: Result<EditIssue>,
    ) -> Result<()> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        let edit = edit?;
        blockers::validate_task(&edit.task)?;
        if edit.base_version < 1 {
            return Err(Error::Invalid("expected a positive issue version"));
        }
        let tx = self.db.transaction()?;
        let issue = id.to_string();
        let version: i64 = tx
            .query_row("SELECT version FROM issues WHERE id=?", [&issue], |row| {
                row.get(0)
            })
            .optional()?
            .ok_or(Error::Missing)?;
        if version != edit.base_version {
            return Err(Error::Conflict("stale issue version"));
        }
        let next = version
            .checked_add(1)
            .ok_or(Error::Conflict("issue version exhausted"))?;
        tx.execute(
            "UPDATE issues SET task=?,version=? WHERE id=?",
            params![edit.task, next, issue],
        )?;
        event(&tx, "issue_edited", "user", &issue, None)?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn list_issues(&self, key: &str, query: Result<IssueList>) -> Result<IssuePage> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        let query = query?;
        let limit = query.limit.unwrap_or(PAGE_LIMIT);
        if !(1..=PAGE_LIMIT).contains(&limit) {
            return Err(Error::Invalid("issue list limit must be 1 to 32"));
        }
        if query
            .search
            .as_ref()
            .is_some_and(|term| term.is_empty() || term.len() > 256 || term.contains('\0'))
        {
            return Err(Error::Invalid(
                "expected 1 to 256 bytes of task search text",
            ));
        }
        if query
            .state
            .as_ref()
            .is_some_and(|state| state.is_empty() || state.len() > 64)
        {
            return Err(Error::Invalid(
                "expected 1 to 64 bytes of workflow state ID",
            ));
        }
        if query.number.is_some_and(|number| number < 1) || query.workflow_revision == Some(0) {
            return Err(Error::Invalid(
                "expected a positive issue number and workflow revision",
            ));
        }

        let (after, through) = self.issue_list_window(query.cursor.as_deref())?;
        // Intersect the cursor and number filter before SQLite chooses its seek bounds.
        let start = after + 1;
        let lower = query.number.unwrap_or(start).max(start);
        let upper = query.number.unwrap_or(through).min(through);
        let mut statement = self.db.prepare(ISSUE_LIST_SQL)?;
        // Apply matches inside the bounded number window. A page that scans the
        // entire window may need to return a cursor even if nothing matched.
        let mut rows = statement.query(params![
            lower,
            upper,
            query.search,
            query.state,
            query.workflow_revision,
            SCAN_LIMIT + 1
        ])?;
        let mut page = IssuePage {
            items: Vec::with_capacity(limit),
            next_cursor: None,
        };
        let mut last = after;
        for examined in 0..=SCAN_LIMIT {
            let Some(row) = rows.next()? else {
                break;
            };
            if examined == SCAN_LIMIT || page.items.len() == limit {
                page.next_cursor = Some(format!("{last}.{through}"));
                break;
            }
            last = row.get(0)?;
            if row.get(6)? {
                page.items.push(IssueSummary {
                    issue_id: row.get(1)?,
                    number: last,
                    task: row.get(2)?,
                    version: row.get(3)?,
                    workflow_revision: row.get(4)?,
                    workflow_state: row.get(5)?,
                });
            }
        }
        Ok(page)
    }

    fn issue_list_window(&self, cursor: Option<&str>) -> Result<(i64, i64)> {
        let Some(cursor) = cursor else {
            let through =
                self.db
                    .query_row("SELECT coalesce(max(number),0) FROM issues", [], |row| {
                        row.get(0)
                    })?;
            return Ok((0, through));
        };
        let (after, through) = cursor
            .split_once('.')
            .filter(|(after, through)| {
                [after, through].iter().all(|part| {
                    !part.is_empty() && part.len() <= 19 && part.bytes().all(|b| b.is_ascii_digit())
                })
            })
            .and_then(|(after, through)| {
                Some((after.parse::<i64>().ok()?, through.parse::<i64>().ok()?))
            })
            .filter(|&(after, through)| after > 0 && after < through)
            .ok_or(Error::Invalid("invalid issue list cursor"))?;
        let valid: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM issues WHERE number=?1)
                 AND EXISTS(SELECT 1 FROM issues WHERE number=?2)",
            params![after, through],
            |row| row.get(0),
        )?;
        if !valid {
            return Err(Error::Invalid("issue list cursor outside this project"));
        }
        Ok((after, through))
    }
}

pub(super) fn require_agent_issue(tx: &Transaction<'_>, run: &str, issue: &str) -> Result<()> {
    let project = agents::agent_scope(tx, run)?.0;
    let visible: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM issues WHERE id=? AND project_id=?)",
        params![issue, project],
        |row| row.get(0),
    )?;
    if !visible {
        return Err(Error::Missing);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::StatementStatus;

    #[test]
    fn sparse_page_vm_work_stays_bounded_at_distant_cursors() {
        let db = schema_reference().unwrap();
        db.execute_batch(
            "WITH RECURSIVE numbers(n) AS (
                 SELECT 1 UNION ALL SELECT n+1 FROM numbers WHERE n<100000
             )
             INSERT INTO issues(number,id,task)
             SELECT n,printf('fixture-%d',n),'routine task' FROM numbers",
        )
        .unwrap();

        let mut steps = Vec::new();
        for after in [0, 49_000, 98_000] {
            let mut statement = db.prepare(ISSUE_LIST_SQL).unwrap();
            let mut rows = statement
                .query(params![
                    after + 1,
                    100_000,
                    "rare",
                    "implement",
                    2,
                    SCAN_LIMIT + 1
                ])
                .unwrap();
            for number in (after + 1)..=(after + SCAN_LIMIT as i64 + 1) {
                let row = rows.next().unwrap().unwrap();
                assert_eq!(row.get::<_, i64>(0).unwrap(), number);
                assert!(!row.get::<_, bool>(6).unwrap());
            }
            assert!(rows.next().unwrap().is_none());
            drop(rows);
            steps.push(statement.get_status(StatementStatus::VmStep));
        }
        eprintln!(
            "SQLite {} VM steps for cursors 0, 49000, 98000: {steps:?}",
            rusqlite::version()
        );
        assert!(steps.iter().all(|&steps| steps < 8_192), "{steps:?}");
        assert!(
            steps.iter().max().unwrap() - steps.iter().min().unwrap() <= 32,
            "{steps:?}"
        );
    }
}
