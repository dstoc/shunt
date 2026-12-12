use super::*;
use crate::issue_comments::{
    AppendComment, Comment, CommentEditReceipt, CommentHistory, CommentPage, CommentReceipt,
    CommentRevision, CommentTarget, EditComment, ListCommentHistory, ListComments, validate_body,
};

const PAGE_ROWS: usize = 32;

#[derive(Clone, Copy)]
enum CommentAuthor<'a> {
    User(&'a str),
    Run(&'a str),
    Integration {
        name: &'a str,
        project: &'a str,
        principal: integration_keys::Principal,
        grant_id: Uuid,
        routed: bool,
    },
}

impl<'a> CommentTarget<'a> {
    fn shared_project(
        self,
        store: &Store,
        key: &str,
    ) -> Result<(&'a str, execution_access::Principal)> {
        match self {
            Self::Unscoped(_) => store.work_project(key, None),
            Self::Scoped { project, .. } => store.work_project(key, Some(project)),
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

    fn integration_issue(self, tx: &Transaction<'_>, keys: &Keys, key: &str) -> Result<String> {
        let Self::Scoped { project, .. } = self else {
            return Err(Error::Unauthorized);
        };
        external_project_grants::read_project_grant(
            tx,
            keys,
            key,
            project,
            crate::integration_grant::Capability::ReadIssues,
        )?;
        self.resolve(tx, project)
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
        let (project, actor) = target.shared_project(self, key)?;
        let request = request?;
        let tx = self.db.transaction()?;
        let issue = target.resolve(&tx, project)?;
        let receipt = append_in(&tx, &issue, CommentAuthor::User(actor.id()), request)?;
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
            append_in(tx, &issue, CommentAuthor::Run(run), request?)
        })
    }

    pub(crate) fn append_integration_comment(
        &mut self,
        key: &str,
        project: &str,
        reference: &str,
        request: Result<AppendComment>,
    ) -> Result<CommentReceipt> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let principal =
            integration_keys::authorize(&tx, &self.keys, integration_keys::Proof::Bearer(key))?;
        let grant = external_project_grants::project_grant_for(&tx, principal, project)?
            .ok_or(Error::Unauthorized)?;
        let name = integration_keys::actor_name(&tx, principal.integration)?;
        let grant_id = grant.grant.grant_id;
        let routed = !grant
            .grant
            .capabilities
            .contains(&crate::integration_grant::Capability::EditIssue);
        let issue = if routed {
            transitions::require_routed_issue(&tx, project, reference, &name, grant_id)?.0
        } else {
            transitions::resolve_integration_issue(&tx, project, reference)?
        };
        let receipt = append_in(
            &tx,
            &issue.to_string(),
            CommentAuthor::Integration {
                name: &name,
                project,
                principal,
                grant_id,
                routed,
            },
            request?,
        )?;
        tx.commit()?;
        Ok(receipt)
    }

    pub(crate) fn edit_comment<'a>(
        &mut self,
        key: &str,
        target: impl Into<CommentTarget<'a>>,
        comment_version: i64,
        request: Result<EditComment>,
    ) -> Result<CommentEditReceipt> {
        let target = target.into();
        let project = match target {
            CommentTarget::Unscoped(_) => agent_work::PROJECT,
            CommentTarget::Scoped { project, .. } => project,
        };
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let actor = execution_access::direct_principal(&tx, &self.keys, key)?;
        let issue = target.resolve(&tx, project)?;
        let receipt = edit_in(&tx, &issue, comment_version, actor.id(), request?)?;
        tx.commit()?;
        Ok(receipt)
    }

    pub(crate) fn comment_history<'a>(
        &self,
        key: &str,
        target: impl Into<CommentTarget<'a>>,
        comment_version: i64,
        query: Result<ListCommentHistory>,
    ) -> Result<CommentHistory> {
        let target = target.into();
        let tx = self.db.unchecked_transaction()?;
        let issue = if crate::api_key::Kind::of(key) == Some(crate::api_key::Kind::Integration) {
            target.integration_issue(&tx, &self.keys, key)?
        } else {
            let (project, _) = target.shared_project(self, key)?;
            target.resolve(&tx, project)?
        };
        let after = query?.after.unwrap_or(0);
        if after < 0 {
            return Err(Error::Invalid(
                "comment history cursor must be a nonnegative revision",
            ));
        }
        history_page(&tx, &issue, comment_version, after)
    }

    pub(crate) fn list_comments<'a>(
        &self,
        key: &str,
        target: impl Into<CommentTarget<'a>>,
        query: Result<ListComments>,
    ) -> Result<CommentPage> {
        let target = target.into();
        let (project, _) = target.shared_project(self, key)?;
        let after = comment_after(query?)?;
        let issue = target.resolve(&self.db, project)?;
        comment_page(&self.db, &issue, after)
    }

    pub(crate) fn list_comments_for_integration<'a>(
        &self,
        key: &str,
        target: impl Into<CommentTarget<'a>>,
        query: Result<ListComments>,
    ) -> Result<CommentPage> {
        let tx = self.db.unchecked_transaction()?;
        let CommentTarget::Scoped { project, reference } = target.into() else {
            return Err(Error::Unauthorized);
        };
        let (id, _) = integration_reads::read_issue(
            &tx,
            &self.keys,
            key,
            project,
            reference,
            crate::integration_grant::Capability::ReadIssues,
        )?;
        let issue = id.to_string();
        comment_page(&tx, &issue, comment_after(query?)?)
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
        "SELECT c.issue_version,c.sequence,a.timestamp,coalesce(e.body,c.body),coalesce(e.revision,1)
         FROM issue_comments c JOIN activity a ON a.sequence=c.sequence
         LEFT JOIN issue_comment_edits e ON e.issue_id=c.issue_id AND e.comment_version=c.issue_version
           AND e.revision=(SELECT max(history.revision) FROM issue_comment_edits history
                           WHERE history.issue_id=c.issue_id AND history.comment_version=c.issue_version)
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
            revision: row.get(4)?,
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

fn history_page(
    db: &Connection,
    issue: &str,
    comment_version: i64,
    after: i64,
) -> Result<CommentHistory> {
    let original = db
        .query_row(
            "SELECT a.timestamp, CASE WHEN ?3=0 THEN c.body END
             FROM issue_comments c JOIN activity a ON a.sequence=c.sequence
             WHERE c.issue_id=?1 AND c.issue_version=?2",
            params![issue, comment_version, after],
            |row| Ok((row.get(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()?
        .ok_or(Error::Missing)?;
    let mut items = Vec::with_capacity(PAGE_ROWS + 1);
    if let (timestamp, Some(body)) = original {
        items.push(CommentRevision {
            revision: 1,
            timestamp,
            body,
        });
    }
    let mut stmt = db.prepare(
        "SELECT e.revision,a.timestamp,e.body FROM issue_comment_edits e
         JOIN activity a ON a.sequence=e.sequence
         WHERE e.issue_id=?1 AND e.comment_version=?2 AND e.revision>?3
         ORDER BY e.revision LIMIT ?4",
    )?;
    for row in stmt.query_map(
        params![issue, comment_version, after, PAGE_ROWS + 1 - items.len()],
        |row| {
            Ok(CommentRevision {
                revision: row.get(0)?,
                timestamp: row.get(1)?,
                body: row.get(2)?,
            })
        },
    )? {
        items.push(row?);
    }
    let next_after = if items.len() > PAGE_ROWS {
        items.pop();
        items.last().map(|item| item.revision)
    } else {
        None
    };
    Ok(CommentHistory { items, next_after })
}

fn edit_in(
    tx: &Transaction<'_>,
    issue: &str,
    comment_version: i64,
    actor: &str,
    request: EditComment,
) -> Result<CommentEditReceipt> {
    let owns: bool = tx
        .query_row(
            "SELECT a.actor=?3 AND a.kind='comment_added' AND a.run_id IS NULL
                AND a.external_credential_id IS NULL
             FROM issue_comments c JOIN activity a ON a.sequence=c.sequence
             WHERE c.issue_id=?1 AND c.issue_version=?2",
            params![issue, comment_version, actor],
            |row| row.get(0),
        )
        .optional()?
        .ok_or(Error::Missing)?;
    if !owns {
        return Err(Error::Unauthorized);
    }
    let revision = request
        .base_revision
        .checked_add(1)
        .filter(|next| *next >= 2)
        .ok_or(Error::Invalid("invalid base comment revision"))?;
    validate_body(&request.body).map_err(Error::Invalid)?;
    let previous = tx
        .query_row(
            "SELECT e.issue_id=?2 AND e.comment_version=?3 AND e.revision=?4 AND e.body=?5 AND a.actor=?6,
                    e.revision,e.issue_version,e.sequence
             FROM issue_comment_edits e JOIN activity a USING(sequence) WHERE e.request_id=?1",
            params![request.request_id.to_string(), issue, comment_version, revision, request.body, actor],
            |row| Ok((row.get::<_, bool>(0)?, CommentEditReceipt {
                revision: row.get(1)?, issue_version: row.get(2)?, sequence: row.get(3)?,
            })),
        )
        .optional()?;
    if let Some((matches, receipt)) = previous {
        return if matches {
            Ok(receipt)
        } else {
            Err(Error::Conflict(
                "request ID already used for a different comment edit",
            ))
        };
    }
    project_archive::allow_issue_write(tx, issue)?;
    let current: i64 = tx.query_row(
        "SELECT coalesce(max(revision),1) FROM issue_comment_edits WHERE issue_id=? AND comment_version=?",
        params![issue, comment_version],
        |row| row.get(0),
    )?;
    if current != request.base_revision {
        return Err(Error::Conflict("stale comment revision"));
    }
    let issue_version = advance_issue_version(tx, issue, issue_version(tx, issue)?)?;
    tx.execute(
        "INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version,comment_version)
         SELECT 'comment_edited',?2,id,workflow_state,version,?3 FROM issues WHERE id=?1",
        params![issue, actor, comment_version],
    )?;
    let sequence = tx.last_insert_rowid();
    tx.execute(
        "INSERT INTO issue_comment_edits(issue_id,comment_version,revision,issue_version,sequence,request_id,body)
         VALUES(?,?,?,?,?,?,?)",
        params![issue, comment_version, revision, issue_version, sequence, request.request_id.to_string(), request.body],
    )?;
    Ok(CommentEditReceipt {
        revision,
        issue_version,
        sequence,
    })
}

fn append_in(
    tx: &Transaction<'_>,
    issue: &str,
    author: CommentAuthor<'_>,
    request: AppendComment,
) -> Result<CommentReceipt> {
    let external;
    let (actor, run, integration) = match author {
        CommentAuthor::User(actor) => (actor, None, None),
        CommentAuthor::Run(run) => (run, Some(run), None),
        CommentAuthor::Integration {
            name, principal, ..
        } => {
            external = format!("external:{name}");
            (
                external.as_str(),
                None,
                Some(principal.integration.to_string()),
            )
        }
    };
    if request
        .blind
        .is_some_and(|blind| blind == request.base_version.is_some())
        || request.base_version.is_some_and(|version| version < 1)
    {
        return Err(Error::Invalid(
            "expected a positive issue version or no version",
        ));
    }
    let request_id = request.request_id.to_string();
    let previous = tx
        .query_row(
            "SELECT c.issue_id=?2 AND base_version IS ?3 AND body=?4
                    AND a.actor=?5 AND a.run_id IS ?6
                    AND (?7 IS NULL OR EXISTS(
                      SELECT 1 FROM integration_key_history h
                      WHERE h.credential_id=a.external_credential_id AND h.integration_id=?7
                        AND NOT EXISTS(
                          SELECT 1 FROM integration_key_history reset
                          JOIN activity marking ON marking.sequence=reset.sequence
                          WHERE reset.integration_id=h.integration_id AND reset.sequence>a.sequence
                            AND marking.kind='integration_key_restored_inactive'))),
                    c.issue_version,c.sequence FROM issue_comments c
             JOIN activity a USING(sequence) WHERE request_id=?1",
            params![
                request_id,
                issue,
                request.base_version,
                request.body,
                actor,
                run,
                integration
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
    }
    validate_body(&request.body).map_err(Error::Invalid)?;
    let version = issue_version(tx, issue)?;
    if request.base_version.is_some_and(|base| base != version) {
        return Err(Error::Conflict("stale issue version"));
    }
    let issue_version = advance_issue_version(tx, issue, version)?;
    match author {
        CommentAuthor::Integration {
            name,
            project,
            principal,
            grant_id,
            routed,
        } => {
            tx.execute(
                "INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version,
                                      external_credential_id,route_actor,route_project_id,route_grant_id)
                 SELECT 'comment_added',?2,id,workflow_state,version,?3,?4,?5,?6 FROM issues WHERE id=?1",
                params![issue, actor, principal.credential.to_string(), routed.then_some(name),
                        routed.then_some(project), routed.then(|| grant_id.to_string())],
            )?;
        }
        _ => event(tx, "comment_added", actor, issue, run)?,
    }
    let sequence = tx.last_insert_rowid();
    if let CommentAuthor::Integration {
        grant_id,
        routed: false,
        ..
    } = author
    {
        issue_metadata::record_grant(tx, sequence, grant_id)?;
    }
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

fn advance_issue_version(tx: &Transaction<'_>, issue: &str, version: i64) -> Result<i64> {
    let issue_version = version
        .checked_add(1)
        .ok_or(Error::Conflict("issue version exhausted"))?;
    preserve_route_version(tx, issue, issue_version)?;
    tx.execute(
        "UPDATE issues SET version=? WHERE id=?",
        params![issue_version, issue],
    )?;
    Ok(issue_version)
}

pub(super) fn issue_version(db: &Connection, issue: &str) -> Result<i64> {
    db.query_row("SELECT version FROM issues WHERE id=?", [issue], |row| {
        row.get(0)
    })
    .optional()?
    .ok_or(Error::Missing)
}
