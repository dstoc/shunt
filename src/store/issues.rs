mod claim_cursor;

use super::*;
use crate::issue_edit::EditIssue;
use crate::issue_list::{IssueList, IssuePage, IssueSummary};
use crate::issue_reference::IssueReference;

const PAGE_LIMIT: usize = 32;
const SCAN_LIMIT: usize = 128;

const ISSUE_LIST_SQL: &str = "SELECT number,i.id,task,version,h.revision,workflow_state,
            (?3 IS NULL OR instr(lower(task),lower(?3))>0)
            AND (?4 IS NULL OR workflow_state IS ?4)
            AND (?5 IS NULL OR h.revision=?5),number
     FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id WHERE i.project_id=?7 AND number BETWEEN ?1 AND ?2
     ORDER BY number LIMIT ?6";

// The live-claim index seeks both the authenticated run and the rowid window.
// Keep claims outermost so unrelated issues never enter the scan.
const CLAIM_LIST_SQL: &str = "SELECT c.rowid,i.id,i.task,i.version,h.revision,i.workflow_state,
            (?3 IS NULL OR instr(lower(i.task),lower(?3))>0)
            AND (?4 IS NULL OR i.workflow_state IS ?4)
            AND (?5 IS NULL OR h.revision=?5)
            AND (?9 IS NULL OR i.number=?9)
            AND i.project_id=?7 AND c.state_entry IS i.state_entry_version AND i.manually_parked=0,i.number
     FROM claims c INDEXED BY run_live_claims
     CROSS JOIN issues i ON i.id=c.issue_id
     CROSS JOIN workflow_heads h ON h.id=i.workflow_id
     WHERE c.run_id=?8 AND c.outcome IS NULL AND c.rowid>?1 AND c.rowid<=?2
     ORDER BY c.rowid LIMIT ?6";

/// An owner issue operand, resolved inside the authorized operation.
pub(crate) enum OwnerIssueOperand<'a> {
    Id(Uuid),
    Reference(&'a str),
}

impl From<Uuid> for OwnerIssueOperand<'_> {
    fn from(id: Uuid) -> Self {
        Self::Id(id)
    }
}

impl<'a> From<&'a str> for OwnerIssueOperand<'a> {
    fn from(reference: &'a str) -> Self {
        Self::Reference(reference)
    }
}

impl OwnerIssueOperand<'_> {
    pub(super) fn resolve(self, db: &Connection, project: Option<&str>) -> Result<String> {
        Ok(self.resolve_id(db, project)?.to_string())
    }

    pub(super) fn resolve_id(self, db: &Connection, project: Option<&str>) -> Result<Uuid> {
        let id = match self {
            Self::Id(id) => id,
            Self::Reference(reference) => match project {
                Some(project) => resolve_project_path_issue(db, project, reference)?,
                None => Uuid::parse_str(reference).map_err(|_| {
                    Error::Invalid("numbered issue references require a project ID")
                })?,
            },
        };
        Ok(id)
    }
}

#[derive(serde::Serialize, ts_rs::TS)]
pub(crate) struct AgentIssueView {
    issue_id: Uuid,
    number: i64,
    title: String,
    description: Option<String>,
    pub(crate) version: i64,
    workflow_state: Option<String>,
    state_entry_version: Option<i64>,
    workflow_revision: i64,
    pub(crate) claimed: bool,
}

impl Store {
    /// Resolve a project only after authenticating the admitted execution.
    pub(super) fn with_run_project<T>(
        &mut self,
        key: &str,
        (run, execution): (Uuid, Uuid),
        operation: impl FnOnce(&Transaction<'_>, &str) -> Result<T>,
    ) -> Result<T> {
        self.agent_transaction(run, key, execution, |tx, run| {
            let (project, _) = agents::agent_scope(tx, run)?;
            operation(tx, &project)
        })
    }

    pub(crate) fn resolve_issue_for_agent(
        &mut self,
        key: &str,
        actor: (Uuid, Uuid),
        reference: &str,
    ) -> Result<Uuid> {
        self.with_run_project(key, actor, |tx, project| {
            resolve_scoped_issue(tx, project, reference)
        })
    }

    pub(crate) fn work_project<'a>(
        &self,
        key: &str,
        requested: Option<&'a str>,
    ) -> Result<(&'a str, execution_access::Principal)> {
        let principal = execution_access::direct_principal(&self.db, &self.keys, key)?;
        let project = requested.unwrap_or(agent_work::PROJECT);
        if !self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM projects WHERE id=?)",
            [project],
            |r| r.get::<_, bool>(0),
        )? {
            return Err(Error::Missing);
        }
        Ok((project, principal))
    }

    pub(crate) fn show_project_issue(
        &self,
        key: &str,
        project: &str,
        reference: &str,
    ) -> Result<Value> {
        let tx = self.db.unchecked_transaction()?;
        let (project, principal) = self.work_project(key, Some(project))?;
        let id = resolve_project_path_issue(&tx, project, reference)?;
        self.show_in_project_as(&tx, project, id, principal.id())
    }

    pub(crate) fn show_project_issue_for_agent(
        &mut self,
        key: &str,
        actor: (Uuid, Uuid),
        selected: &str,
        reference: &str,
    ) -> Result<AgentIssueView> {
        self.with_run_project(key, actor, |tx, project| {
            let id = resolve_agent_show_reference(tx, project, selected, reference)?;
            read_agent_issue(tx, id)
        })
    }

    pub(crate) fn show_for_agent(
        &mut self,
        key: &str,
        actor: (Uuid, Uuid),
        id: Uuid,
    ) -> Result<AgentIssueView> {
        self.with_run_project(key, actor, |tx, project| {
            require_project_issue(tx, project, &id.to_string())?;
            read_agent_issue(tx, id)
        })
    }

    pub(crate) fn resume_issue<'a>(
        &mut self,
        key: &str,
        project: Option<&str>,
        id: impl Into<OwnerIssueOperand<'a>>,
        base_version: i64,
    ) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let editor = project_graph::Editor::authorize(
            &tx,
            &self.keys,
            key,
            crate::integration_grant::Capability::ParkIssue,
        )?;
        let selected = editor.require_project(&tx, project)?;
        if base_version < 1 {
            return Err(Error::Invalid("expected a positive issue version"));
        }
        let issue = id
            .into()
            .resolve(&tx, project)
            .map_err(|e| editor.conceal_missing(e))?;
        issues::require_project_issue(&tx, selected, &issue)
            .map_err(|e| editor.conceal_missing(e))?;
        project_archive::allow_write(&tx, selected)?;
        restore::allow_work(&tx)?;
        let (version, manual, strikes, category): (i64, bool, i64, Option<String>) = tx
            .query_row(
                "SELECT i.version,i.manually_parked,i.strikes,s.kind FROM issues i
                 LEFT JOIN current_workflow_states s ON (s.workflow_id,s.id)=(i.workflow_id,i.workflow_state)
                 WHERE i.id=?",
                [&issue],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?
            .ok_or(Error::Missing)?;
        if version != base_version {
            return Err(Error::Conflict("stale issue version"));
        }
        let next = version
            .checked_add(1)
            .ok_or(Error::Conflict("issue version exhausted"))?;
        if manual {
            if !matches!(category.as_deref(), Some("backlog" | "active")) {
                return Err(Error::Conflict("only a parked issue can resume"));
            }
            // Keep real sub-threshold stall evidence. Resuming a park for
            // both reasons clears both and lets routing run again.
            let strikes = if strikes >= i64::from(STALL_LIMIT.get()) {
                0
            } else {
                strikes
            };
            tx.execute(
                "UPDATE issues SET manually_parked=0,strikes=?2,version=?3 WHERE id=?1",
                params![issue, strikes, next],
            )?;
            event(
                &tx,
                "issue_manual_park_cleared",
                editor.actor(),
                &issue,
                None,
            )?;
            editor.record(
                &tx,
                tx.last_insert_rowid(),
                project_graph::Operands::Park(None),
            )?;
            tx.commit()?;
            return Ok(());
        }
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
        event(&tx, "issue_retry_resumed", editor.actor(), &issue, None)?;
        editor.record(
            &tx,
            tx.last_insert_rowid(),
            project_graph::Operands::Park(None),
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn edit_issue(
        &mut self,
        key: &str,
        id: Uuid,
        edit: Result<EditIssue>,
    ) -> Result<()> {
        self.edit_issue_as(key, None, id, edit)
    }

    pub(crate) fn edit_issue_as<'a>(
        &mut self,
        key: &str,
        project: Option<&str>,
        id: impl Into<OwnerIssueOperand<'a>>,
        edit: Result<EditIssue>,
    ) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let editor = issue_metadata::Editor::authorize(
            &tx,
            &self.keys,
            key,
            project,
            issue_metadata::Field::Title,
        )?;
        let project = project.unwrap_or(agent_work::PROJECT);
        if !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM projects WHERE id=?)",
            [project],
            |r| r.get::<_, bool>(0),
        )? {
            return Err(Error::Missing);
        }
        Self::edit_issue_in_project_as(&tx, project, id, edit, &editor)?;
        tx.commit()?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn edit_issue_in_project<'a>(
        &mut self,
        project: &str,
        id: impl Into<OwnerIssueOperand<'a>>,
        edit: Result<EditIssue>,
    ) -> Result<()> {
        let tx = self.db.transaction()?;
        Self::edit_issue_in_project_as(
            &tx,
            project,
            id,
            edit,
            &issue_metadata::Editor::direct("user"),
        )?;
        tx.commit()?;
        Ok(())
    }

    fn edit_issue_in_project_as<'a>(
        tx: &Transaction<'_>,
        project: &str,
        id: impl Into<OwnerIssueOperand<'a>>,
        edit: Result<EditIssue>,
        editor: &issue_metadata::Editor,
    ) -> Result<()> {
        let edit = edit?;
        blockers::validate_title(&edit.task)?;
        if edit.base_version < 1 {
            return Err(Error::Invalid("expected a positive issue version"));
        }
        let issue = id.into().resolve(tx, Some(project))?;
        let version: i64 = tx
            .query_row(
                "SELECT version FROM issues WHERE id=? AND project_id=?",
                params![issue, project],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(Error::Missing)?;
        project_archive::allow_write(tx, project)?;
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
        editor.record(tx, &issue, "issue_edited")?;
        Ok(())
    }

    pub(crate) fn list_issues(
        &self,
        key: &str,
        project: Option<&str>,
        query: Result<IssueList>,
    ) -> Result<IssuePage> {
        if crate::api_key::Kind::of(key) == Some(crate::api_key::Kind::Integration) {
            let project = project.ok_or(Error::Unauthorized)?;
            let tx = self.db.unchecked_transaction()?;
            external_project_grants::read_project_grant(
                &tx,
                &self.keys,
                key,
                project,
                crate::integration_grant::Capability::ReadIssues,
            )?;
            return Self::list_issues_in(&tx, project, query?, None);
        }
        let (project, _) = self.work_project(key, project)?;
        self.list_project_issues(project, query?)
    }

    pub(crate) fn owner_issue_project(
        &self,
        key: &str,
        requested: Option<&str>,
    ) -> Result<&'static str> {
        execution_access::require_owner(&self.db, &self.keys, key)?;
        let configured = agent_work::PROJECT;
        if requested.is_some_and(|project| project != configured) {
            return Err(Error::Missing);
        }
        Ok(configured)
    }

    pub(crate) fn list_issues_for_agent(
        &mut self,
        key: &str,
        (run, execution): (Uuid, Uuid),
        query: Result<IssueList>,
    ) -> Result<IssuePage> {
        let cursor_seed = query
            .as_ref()
            .is_ok_and(|query| query.claimed)
            .then(|| self.keys.claim_list_cursor_seed());
        self.agent_transaction(run, key, execution, |tx, run| {
            let (project, _) = agents::agent_scope(tx, run)?;
            let claim_scope = cursor_seed.as_ref().map(|seed| (run, execution, seed));
            Self::list_issues_in(tx, &project, query?, claim_scope)
        })
    }

    pub(crate) fn list_project_issues(&self, project: &str, query: IssueList) -> Result<IssuePage> {
        Self::list_issues_in(&self.db, project, query, None)
    }

    fn list_issues_in(
        db: &Connection,
        project: &str,
        query: IssueList,
        agent: Option<(&str, Uuid, &ring::hmac::Key)>,
    ) -> Result<IssuePage> {
        let claim_scope = if query.claimed {
            Some(agent.ok_or(Error::Invalid("claimed issue listing requires a run key"))?)
        } else {
            None
        };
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
                "expected 1 to 256 bytes of title search text",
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

        if let Some((run, execution, cursor_seed)) = claim_scope {
            let claim_cursor = claim_cursor::ClaimCursor::new(project, run, execution, &query)?;
            let (after, through) = if let Some(cursor) = query.cursor.as_deref() {
                claim_cursor.open(cursor_seed, cursor)?
            } else {
                // Later claims are excluded from subsequent pages. Claims
                // released since the first page must no longer appear.
                let through = db.query_row(
                    "SELECT coalesce(max(rowid),0) FROM claims INDEXED BY run_live_claims
                     WHERE run_id=?1 AND outcome IS NULL",
                    [run],
                    |row| row.get(0),
                )?;
                (0, through)
            };
            let mut statement = db.prepare(CLAIM_LIST_SQL)?;
            let rows = statement.query(params![
                after,
                through,
                query.search,
                query.state,
                query.workflow_revision,
                SCAN_LIMIT + 1,
                project,
                run,
                query.number
            ])?;
            return Self::read_issue_page(rows, limit, after, |last| {
                claim_cursor.seal(cursor_seed, last, through)
            });
        }

        let (after, through) = Self::issue_list_window(db, project, query.cursor.as_deref())?;
        // Intersect the cursor and number filter before SQLite chooses its seek bounds.
        let start = after + 1;
        let lower = query.number.unwrap_or(start).max(start);
        let upper = query.number.unwrap_or(through).min(through);
        let mut statement = db.prepare(ISSUE_LIST_SQL)?;
        // Apply matches inside the bounded number window. A page that scans the
        // entire window may need to return a cursor even if nothing matched.
        let rows = statement.query(params![
            lower,
            upper,
            query.search,
            query.state,
            query.workflow_revision,
            SCAN_LIMIT + 1,
            project
        ])?;
        Self::read_issue_page(rows, limit, after, |last| {
            Ok(format!("{project}.{last}.{through}"))
        })
    }

    fn read_issue_page(
        mut rows: rusqlite::Rows<'_>,
        limit: usize,
        after: i64,
        cursor: impl FnOnce(i64) -> Result<String>,
    ) -> Result<IssuePage> {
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
                page.next_cursor = Some(cursor(last)?);
                break;
            }
            last = row.get(0)?;
            if row.get(6)? {
                page.items.push(IssueSummary {
                    issue_id: row.get(1)?,
                    number: row.get(7)?,
                    title: row.get(2)?,
                    version: row.get(3)?,
                    workflow_revision: row.get(4)?,
                    workflow_state: row.get(5)?,
                });
            }
        }
        Ok(page)
    }

    fn issue_list_window(
        db: &Connection,
        project: &str,
        cursor: Option<&str>,
    ) -> Result<(i64, i64)> {
        let Some(cursor) = cursor else {
            let through = issue_number_high_water(db, project)?;
            return Ok((0, through));
        };
        let bounds = cursor
            .strip_prefix(project)
            .and_then(|cursor| cursor.strip_prefix('.'))
            .ok_or(Error::Invalid("issue list cursor outside this project"))?;
        let (after, through) = Self::cursor_bounds(bounds)?;
        let valid: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM issues WHERE project_id=?3 AND number=?1)
                 AND EXISTS(SELECT 1 FROM issues WHERE project_id=?3 AND number=?2)",
            params![after, through, project],
            |row| row.get(0),
        )?;
        if !valid {
            return Err(Error::Invalid("issue list cursor outside this project"));
        }
        Ok((after, through))
    }

    fn cursor_bounds(bounds: &str) -> Result<(i64, i64)> {
        bounds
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
            .ok_or(Error::Invalid("invalid issue list cursor"))
    }
}

pub(super) fn read_agent_issue(db: &Connection, id: Uuid) -> Result<AgentIssueView> {
    Ok(db.query_row(
        "SELECT i.number,i.task,i.version,i.workflow_state,i.state_entry_version,h.revision,i.description,
                EXISTS(SELECT 1 FROM claims c WHERE c.issue_id=i.id AND c.outcome IS NULL)
         FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id WHERE i.id=?",
        [id.to_string()],
        |row| {
            Ok(AgentIssueView {
                issue_id: id,
                number: row.get(0)?,
                title: row.get(1)?,
                description: row.get(6)?,
                version: row.get(2)?,
                workflow_state: row.get(3)?,
                state_entry_version: row.get(4)?,
                workflow_revision: row.get(5)?,
                claimed: row.get(7)?,
            })
        },
    )?)
}

pub(super) fn resolve_agent_show_reference(
    db: &Connection,
    project: &str,
    selected: &str,
    reference: &str,
) -> Result<Uuid> {
    if selected != AUTO_PROJECT_ID && selected != project {
        return Err(Error::Missing);
    }
    resolve_project_path_issue(db, project, reference)
}

pub(super) fn resolve_project_path_issue(
    db: &Connection,
    project: &str,
    reference: &str,
) -> Result<Uuid> {
    // The path already provides the project, so the operand cannot qualify it again.
    match reference.parse() {
        Ok(reference @ (IssueReference::Id(_) | IssueReference::Number { project: None, .. })) => {
            lookup_scoped_issue(db, project, reference)
        }
        _ => Err(Error::Invalid("expected an issue UUID or positive number")),
    }
}

pub(super) fn resolve_scoped_issue(
    db: &Connection,
    project: &str,
    reference: &str,
) -> Result<Uuid> {
    lookup_scoped_issue(db, project, reference.parse().map_err(Error::Invalid)?)
}

fn lookup_scoped_issue(db: &Connection, project: &str, reference: IssueReference) -> Result<Uuid> {
    match reference {
        IssueReference::Id(id) => {
            require_project_issue(db, project, &id.to_string())?;
            Ok(id)
        }
        IssueReference::Number {
            project: selected,
            number,
        } => {
            if selected.as_deref().is_some_and(|id| id != project) {
                return Err(Error::Missing);
            }
            let id: String = db
                .query_row(
                    "SELECT id FROM issues WHERE project_id=?1 AND number=?2",
                    params![project, number],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or(Error::Missing)?;
            parse_id(&id)
        }
    }
}

fn issue_number_high_water(db: &Connection, project: &str) -> Result<i64> {
    Ok(db.query_row(
        "SELECT coalesce(max(number),0) FROM issues WHERE project_id=?",
        [project],
        |row| row.get(0),
    )?)
}

pub(super) fn next_issue_number(tx: &Transaction<'_>, project: &str) -> Result<i64> {
    issue_number_high_water(tx, project)?
        .checked_add(1)
        .ok_or(Error::Conflict("project issue numbers exhausted"))
}

pub(super) fn require_project_issue(db: &Connection, project: &str, issue: &str) -> Result<()> {
    let visible: bool = db.query_row(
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
    fn project_path_treats_simple_numeric_uuid_as_uuid() -> anyhow::Result<()> {
        let db = schema_reference()?;
        let uuid = Uuid::from_u128(0x1234);
        let other = Uuid::new_v4();
        db.execute(
            "INSERT INTO issues(number,id,task) VALUES(1234,?1,'number'),(2,?2,'uuid')",
            params![other.to_string(), uuid.to_string()],
        )?;
        assert_eq!(resolve_project_path_issue(&db, "default", "1234")?, other);
        let numeric_uuid = uuid.simple().to_string();
        assert!(numeric_uuid.bytes().all(|b| b.is_ascii_digit()));
        assert_eq!(
            resolve_project_path_issue(&db, "default", &numeric_uuid)?,
            uuid
        );
        assert!(matches!(
            resolve_project_path_issue(&db, "default", "default/1"),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            resolve_project_path_issue(&db, "wrong", &uuid.simple().to_string()),
            Err(Error::Missing)
        ));
        Ok(())
    }

    #[test]
    fn project_numbers_lookup_cursors_and_proposals_stay_in_scope() {
        use super::super::recovery_tests::Fixture;
        use crate::issue_comments::{AppendComment, ListComments};

        let fixture = Fixture::new();
        let mut store = fixture.open();
        let workflow = definitions::STARTER_WORKFLOW.to_string();
        let default = agent_work::PROJECT;
        let sibling = "sibling";
        store
            .db
            .execute(
                "INSERT INTO projects(id,name,default_workflow_id) VALUES (?1,?1,?2)",
                params![sibling, workflow],
            )
            .unwrap();
        assert_eq!(
            store
                .db
                .query_row("SELECT count(*) FROM configured_project", [], |r| r
                    .get::<_, u32>(0))
                .unwrap(),
            1
        );
        let create = |store: &mut Store, project, label: &str| {
            let request = Uuid::new_v4();
            let body = || CreateIssue {
                workflow_id: None,
                request_id: request,
                title: label.into(),
                description: None,
                blocked_by: Default::default(),
                blocks: Default::default(),
                duplicate_of: None,
            };
            let id = store.create_in_project(project, body()).unwrap().issue_id;
            assert_eq!(
                store.create_in_project(project, body()).unwrap().issue_id,
                id
            );
            id
        };
        let default_first = create(&mut store, default, "default first");
        let sibling_first = create(&mut store, sibling, "sibling first");
        assert_ne!(default_first, sibling_first);
        let detail = store.show("test-user", default_first).unwrap();
        assert_eq!(detail["issue_id"], default_first.to_string());
        assert_eq!(detail["number"], 1);
        assert_eq!(detail["title"], "default first");
        for id in [sibling_first, Uuid::nil()] {
            assert!(matches!(store.show("test-user", id), Err(Error::Missing)));
        }
        for id in [default_first, sibling_first, Uuid::nil()] {
            assert!(matches!(
                store.show("test-runner", id),
                Err(Error::Unauthorized)
            ));
        }
        let before = activity::high_water(&store.db).unwrap();
        let edit = |base_version| {
            Ok(EditIssue {
                task: "updated task".into(),
                base_version,
            })
        };
        for id in [sibling_first, Uuid::nil()] {
            for base in [1, 2] {
                assert!(matches!(
                    store.edit_issue("test-user", id, edit(base)),
                    Err(Error::Missing)
                ));
            }
        }
        let sibling_issue: (String, i64) = store
            .db
            .query_row(
                "SELECT task,version FROM issues WHERE id=?",
                [sibling_first.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(sibling_issue, ("sibling first".into(), 1));
        assert_eq!(activity::high_water(&store.db).unwrap(), before);
        store
            .edit_issue("test-user", default_first, edit(1))
            .unwrap();
        let detail = store.show("test-user", default_first).unwrap();
        assert_eq!(detail["title"], "updated task");
        assert_eq!(detail["version"], 2);
        assert_eq!(activity::high_water(&store.db).unwrap(), before + 1);
        let event: (String, String, i64) = store
            .db
            .query_row(
                "SELECT kind,issue_id,issue_version FROM activity WHERE sequence>?",
                [before],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(event, ("issue_edited".into(), default_first.to_string(), 2));
        let default_second = create(&mut store, default, "default second");
        let sibling_second = create(&mut store, sibling, "sibling second");

        let page = |store: &Store, project, query| {
            store.list_project_issues(project, serde_json::from_value(query).unwrap())
        };
        let owner_lookup = store
            .list_issues(
                "test-user",
                None,
                Ok(serde_json::from_value(json!({"number":1})).unwrap()),
            )
            .unwrap();
        assert_eq!(owner_lookup.items.len(), 1);
        assert_eq!(owner_lookup.items[0].issue_id, default_first.to_string());
        assert!(matches!(
            store.list_issues(
                "test-user",
                Some(sibling),
                Err(Error::Invalid("invalid query"))
            ),
            Err(Error::Invalid("invalid query"))
        ));
        let qualified = store
            .list_issues(
                "test-user",
                Some(sibling),
                Ok(serde_json::from_value(json!({"number":1})).unwrap()),
            )
            .unwrap();
        assert_eq!(qualified.items[0].issue_id, sibling_first.to_string());
        assert!(matches!(
            store.list_issues(
                "test-runner",
                Some(sibling),
                Err(Error::Invalid("invalid query"))
            ),
            Err(Error::Unauthorized)
        ));
        for (project, first, second, other) in [
            (default, default_first, default_second, sibling),
            (sibling, sibling_first, sibling_second, default),
        ] {
            let list = page(&store, project, json!({"limit":1})).unwrap();
            assert_eq!(list.items.len(), 1);
            assert_eq!(list.items[0].number, 1);
            assert_eq!(list.items[0].issue_id, first.to_string());
            let lookup = page(&store, project, json!({"number":1})).unwrap();
            assert_eq!(lookup.items.len(), 1);
            assert_eq!(lookup.items[0].issue_id, first.to_string());
            let next = json!({"cursor":list.next_cursor.unwrap()});
            assert!(matches!(
                page(&store, other, next.clone()),
                Err(Error::Invalid(_))
            ));
            let continued = page(&store, project, next).unwrap();
            assert_eq!(continued.items.len(), 1);
            assert_eq!(continued.items[0].issue_id, second.to_string());
        }

        let run =
            recovery_tests::register_fixture_sibling(&fixture, &mut store, sibling, &workflow)
                .unwrap();
        let key = store.keys.issue(run);
        let execution = Uuid::new_v4();
        store.admit_agent(run, &key, execution, |_| Ok(())).unwrap();
        store
            .claim_issue(
                run,
                &key,
                execution,
                agents::ClaimRequest {
                    issue: sibling_first,
                    request: Uuid::new_v4(),
                    version: 1,
                },
                |_, _| Ok(None),
            )
            .unwrap();
        let request_id = Uuid::new_v4();
        let body = || ProposeIssue {
            execution_id: execution,
            request_id,
            title: "scoped child".into(),
            description: None,
            blocked_by: Default::default(),
            blocks: [sibling_first.to_string()].into(),
        };
        let child = store.propose(run, &key, body()).unwrap().issue_id;
        assert_eq!(store.propose(run, &key, body()).unwrap().issue_id, child);
        let lookup = page(&store, sibling, json!({"number":3})).unwrap();
        assert_eq!(lookup.items.len(), 1);
        assert_eq!(lookup.items[0].issue_id, child.to_string());
        assert!(
            page(&store, default, json!({"number":3}))
                .unwrap()
                .items
                .is_empty()
        );

        let comment = |request_id| {
            Ok(AppendComment {
                body: "fixture comment".into(),
                base_version: None,
                blind: true,
                request_id,
            })
        };
        let sibling_request = Uuid::new_v4();
        let sibling_comment = store
            .append_agent_comment(
                &key,
                (run, execution),
                sibling_second,
                comment(sibling_request),
            )
            .unwrap();
        let before = activity::high_water(&store.db).unwrap();
        let fresh = Uuid::new_v4();
        let list = || Ok(ListComments { after: None });
        for id in [sibling_second, Uuid::nil()] {
            assert!(matches!(
                store.list_comments("test-user", id, list()),
                Err(Error::Missing)
            ));
            for request_id in [sibling_request, fresh] {
                assert!(matches!(
                    store.append_comment("test-user", id, comment(request_id)),
                    Err(Error::Missing)
                ));
            }
        }
        assert_eq!(activity::high_water(&store.db).unwrap(), before);
        let stored: (i64, i64) = store.db.query_row(
            "SELECT version, (SELECT count(*) FROM issue_comments WHERE issue_id=i.id) FROM issues i WHERE id=?",
            [sibling_second.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        assert_eq!(stored, (sibling_comment.issue_version, 1));

        let local = store
            .append_comment("test-user", default_second, comment(fresh))
            .unwrap();
        let page = store
            .list_comments("test-user", default_second, list())
            .unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].body, "fixture comment");
        assert_eq!(page.items[0].receipt.sequence, local.sequence);
    }

    #[test]
    fn claimed_list_examines_live_claims_in_the_run_window() {
        let db = schema_reference().unwrap();
        let mut query = db
            .prepare(&format!("EXPLAIN QUERY PLAN {CLAIM_LIST_SQL}"))
            .unwrap();
        let steps = query
            .query_map(
                params![
                    100,
                    200,
                    None::<String>,
                    None::<String>,
                    None::<u32>,
                    SCAN_LIMIT + 1,
                    agent_work::PROJECT,
                    "fixture-run",
                    None::<i64>
                ],
                |row| row.get::<_, String>(3),
            )
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            steps[0].contains(
                "SEARCH c USING INDEX run_live_claims (run_id=? AND rowid>? AND rowid<?)"
            ),
            "{steps:?}"
        );
        assert!(
            steps
                .iter()
                .all(|step| !step.contains("SCAN") && !step.contains("TEMP B-TREE")),
            "{steps:?}"
        );
    }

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
                    SCAN_LIMIT + 1,
                    agent_work::PROJECT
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
