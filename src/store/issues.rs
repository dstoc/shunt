use super::*;
use crate::issue_list::{IssueList, IssuePage, IssueSummary};

const PAGE_LIMIT: usize = 32;
const SCAN_LIMIT: usize = 128;

impl Store {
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
        let mut statement = self.db.prepare(
            "SELECT number,id,task,version,workflow_revision,workflow_state,
                    (?5 IS NULL OR instr(lower(task),lower(?5))>0)
                    AND (?6 IS NULL OR workflow_state IS ?6)
                    AND (?7 IS NULL OR workflow_revision=?7)
             FROM issues WHERE number>?1 AND number<=?2 AND number BETWEEN ?3 AND ?4
             ORDER BY number LIMIT ?8",
        )?;
        // Apply matches inside the bounded number window. A page that scans the
        // entire window may need to return a cursor even if nothing matched.
        let mut rows = statement.query(params![
            after,
            through,
            query.number.unwrap_or(1),
            query.number.unwrap_or(through),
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
