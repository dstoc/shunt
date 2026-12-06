use super::*;
use crate::issue_comments::{
    AppendComment, Comment, CommentPage, CommentReceipt, CommentTarget, ListComments,
};

const PAGE_ROWS: usize = 32;

impl<'a> CommentTarget<'a> {
    fn owner_project(self, store: &Store, key: &str) -> Result<&'a str> {
        match self {
            Self::Unscoped(_) => store.owner_issue_project(key, None),
            Self::Scoped { project, .. } => store.owner_registry_project(key, project),
        }
    }

    fn resolve(self, db: &Connection, project: &str) -> Result<String> {
        match self {
            Self::Unscoped(id) => {
                let issue = id.to_string();
                issues::require_project_issue(db, project, &issue)?;
                Ok(issue)
            }
            Self::Scoped { reference, .. } => {
                Ok(issues::resolve_project_path_issue(db, project, reference)?.to_string())
            }
        }
    }

    fn resolve_for_run(self, tx: &Transaction<'_>, run: &str) -> Result<String> {
        let (project, _) = agents::agent_scope(tx, run)?;
        if let Self::Scoped {
            project: selected, ..
        } = self
            && selected != AUTO_PROJECT_ID
            && selected != project
        {
            return Err(Error::Missing);
        }
        self.resolve(tx, &project)
    }
}

impl Store {
    pub(crate) fn append_comment<'a>(
        &mut self,
        key: &str,
        target: impl Into<CommentTarget<'a>>,
        request: Result<AppendComment>,
    ) -> Result<CommentReceipt> {
        let target = target.into();
        let project = target.owner_project(self, key)?;
        let request = request?;
        let tx = self.db.transaction()?;
        let issue = target.resolve(&tx, project)?;
        let receipt = append_in(&tx, &issue, None, request)?;
        tx.commit()?;
        Ok(receipt)
    }

    pub(crate) fn append_agent_comment<'a>(
        &mut self,
        key: &str,
        (run, execution): (Uuid, Uuid),
        target: impl Into<CommentTarget<'a>>,
        request: Result<AppendComment>,
    ) -> Result<CommentReceipt> {
        let target = target.into();
        self.agent_transaction(run, key, execution, |tx, run| {
            let issue = target.resolve_for_run(tx, run)?;
            append_in(tx, &issue, Some(run), request?)
        })
    }

    pub(crate) fn list_comments<'a>(
        &self,
        key: &str,
        target: impl Into<CommentTarget<'a>>,
        query: Result<ListComments>,
    ) -> Result<CommentPage> {
        let target = target.into();
        let project = target.owner_project(self, key)?;
        let after = comment_after(query?)?;
        let issue = target.resolve(&self.db, project)?;
        comment_page(&self.db, &issue, after)
    }

    pub(crate) fn list_comments_for_agent<'a>(
        &mut self,
        key: &str,
        (run, execution): (Uuid, Uuid),
        target: impl Into<CommentTarget<'a>>,
        query: Result<ListComments>,
    ) -> Result<CommentPage> {
        let target = target.into();
        self.agent_transaction(run, key, execution, |tx, run| {
            let issue = target.resolve_for_run(tx, run)?;
            comment_page(tx, &issue, comment_after(query?)?)
        })
    }
}

fn comment_after(query: ListComments) -> Result<i64> {
    let after = query.after.unwrap_or(0);
    if after < 0 {
        return Err(Error::Invalid(
            "comment cursor must be a nonnegative issue version",
        ));
    }
    Ok(after)
}

fn comment_page(db: &Connection, issue: &str, after: i64) -> Result<CommentPage> {
    let mut stmt = db.prepare(
        "SELECT c.issue_version,c.sequence,a.timestamp,c.body
         FROM issue_comments c JOIN activity a ON a.sequence=c.sequence
         WHERE c.issue_id=? AND c.issue_version>? ORDER BY c.issue_version LIMIT ?",
    )?;
    let mut rows = stmt.query(params![issue, after, PAGE_ROWS + 1])?;
    let mut items = Vec::with_capacity(PAGE_ROWS);
    while items.len() < PAGE_ROWS {
        let Some(row) = rows.next()? else { break };
        items.push(Comment {
            receipt: CommentReceipt {
                issue_version: row.get(0)?,
                sequence: row.get(1)?,
            },
            timestamp: row.get(2)?,
            body: row.get(3)?,
        });
    }
    let next_after = if rows.next()?.is_some() {
        items.last().map(|comment| comment.receipt.issue_version)
    } else {
        None
    };
    Ok(CommentPage { items, next_after })
}

fn append_in(
    tx: &Transaction<'_>,
    issue: &str,
    run: Option<&str>,
    request: AppendComment,
) -> Result<CommentReceipt> {
    let request_id = request.request_id.to_string();
    let previous = tx
        .query_row(
            "SELECT c.issue_id=?2 AND base_version IS ?3 AND body=?4 AND (base_version IS NULL)=?5
                    AND a.actor=?6 AND a.run_id IS ?7,
                    c.issue_version,c.sequence FROM issue_comments c
             JOIN activity a USING(sequence) WHERE request_id=?1",
            params![
                request_id,
                issue,
                request.base_version,
                request.body,
                request.blind,
                run.unwrap_or("user"),
                run
            ],
            |row| {
                Ok((
                    row.get::<_, bool>(0)?,
                    CommentReceipt {
                        issue_version: row.get(1)?,
                        sequence: row.get(2)?,
                    },
                ))
            },
        )
        .optional()?;
    if let Some((matches, receipt)) = previous {
        if !matches {
            return Err(Error::Conflict(
                "request ID already used for a different comment",
            ));
        }
        return Ok(receipt);
    }
    project_archive::allow_issue_write(tx, issue)?;
    if run.is_some() {
        restore::allow_work(tx)?;
        let claimed: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM claims WHERE issue_id=? AND outcome IS NULL)",
            [issue],
            |row| row.get(0),
        )?;
        if claimed {
            return Err(Error::Conflict("issue already claimed"));
        }
    }
    if request.blind == request.base_version.is_some()
        || request.base_version.is_some_and(|version| version < 1)
    {
        return Err(Error::Invalid(
            "provide a positive base version or explicit blind mode",
        ));
    }
    request.validate_body().map_err(Error::Invalid)?;
    let version = issue_version(tx, issue)?;
    if request.base_version.is_some_and(|base| base != version) {
        return Err(Error::Conflict("stale issue version"));
    }
    let issue_version = version
        .checked_add(1)
        .ok_or(Error::Conflict("issue version exhausted"))?;
    // The Rego snapshot contains no comments or issue version. Carry a
    // current result forward so the comment event sees the existing route.
    tx.execute(
        "UPDATE agent_routes SET issue_version=?2
             WHERE issue_id=?1 AND EXISTS (
                 SELECT 1 FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id
                 JOIN routing_policy p ON p.singleton=1
                 WHERE i.id=?1 AND p.source IS NOT NULL
                   AND (agent_routes.issue_version,agent_routes.state_entry_version,
                        agent_routes.workflow_id,agent_routes.state_id,
                        agent_routes.workflow_revision,agent_routes.policy_revision)
                       = (i.version,i.state_entry_version,i.workflow_id,i.workflow_state,h.revision,p.revision)
             )",
        params![issue, issue_version],
    )?;
    tx.execute(
        "UPDATE issues SET version=? WHERE id=?",
        params![issue_version, issue],
    )?;
    event(tx, "comment_added", run.unwrap_or("user"), issue, run)?;
    let sequence = tx.last_insert_rowid();
    tx.execute(
        "INSERT INTO issue_comments(issue_id,issue_version,sequence,request_id,base_version,body)
             VALUES(?,?,?,?,?,?)",
        params![
            issue,
            issue_version,
            sequence,
            request_id,
            request.base_version,
            request.body
        ],
    )?;
    Ok(CommentReceipt {
        issue_version,
        sequence,
    })
}

fn issue_version(db: &Connection, issue: &str) -> Result<i64> {
    db.query_row("SELECT version FROM issues WHERE id=?", [issue], |row| {
        row.get(0)
    })
    .optional()?
    .ok_or(Error::Missing)
}
