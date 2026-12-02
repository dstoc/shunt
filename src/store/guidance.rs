//! Scoped prompt versions and append-only evidence for the single tracer project.
use super::*;

const BODY_LIMIT: usize = 8192;
const PAGE_SIZE: usize = 8;

fn validate_state(db: &Connection, revision: u32, state: &WorkflowStateId) -> Result<()> {
    let known: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM workflow_states WHERE revision=? AND id=?)",
        params![revision, state.as_str()],
        |row| row.get(0),
    )?;
    if !known {
        return Err(Error::Invalid("unknown workflow state"));
    }
    Ok(())
}

pub(super) fn resolve(
    db: &Connection,
    base: &str,
    workflow_revision: u32,
    state: &WorkflowStateId,
) -> Result<Option<(String, Vec<PromptVersion>)>> {
    let mut query = db.prepare(
        "SELECT v.item,v.revision,v.body FROM prompt_versions first
         JOIN prompt_versions v ON first.item=v.item AND v.revision=(
            SELECT max(revision) FROM prompt_versions WHERE item=first.item)
         WHERE first.revision=1 AND v.body IS NOT NULL AND v.state IS ? AND v.workflow_revision IS ?
         ORDER BY first.sequence",
    )?;
    let mut text = base.to_owned();
    let mut versions = Vec::new();
    for scope in [None, Some(state.as_str())] {
        let mut rows = query.query(params![scope, scope.map(|_| workflow_revision)])?;
        while let Some(row) = rows.next()? {
            let body: String = row.get(2)?;
            let separator = if text.is_empty() { "" } else { "\n\n" };
            if text.len() + separator.len() + body.len() > BODY_LIMIT {
                return Ok(None);
            }
            text.push_str(separator);
            text.push_str(&body);
            versions.push(PromptVersion {
                item: parse_id(&row.get::<_, String>(0)?)?,
                revision: row.get(1)?,
            });
        }
    }
    Ok(Some((text, versions)))
}

pub(super) fn journal_head(
    db: &Connection,
    workflow_revision: u32,
    state: &WorkflowStateId,
) -> Result<i64> {
    Ok(db.query_row(
        "SELECT coalesce(max(revision),0) FROM journal_entries WHERE workflow_revision=? AND state=?",
        params![workflow_revision,state.as_str()],
        |r| r.get(0),
    )?)
}

fn page(
    db: &Connection,
    workflow_revision: u32,
    state: &WorkflowStateId,
    through: i64,
    after: i64,
) -> Result<Value> {
    if after < 0 || after > through {
        return Err(Error::Invalid("cursor outside journal snapshot"));
    }
    let mut stmt = db.prepare(
        "SELECT revision,run_id,request_id,body FROM journal_entries
        WHERE workflow_revision=? AND state=? AND revision>? AND revision<=? ORDER BY revision LIMIT ?",
    )?;
    let entries = stmt
        .query_map(
            params![workflow_revision, state.as_str(), after, through, PAGE_SIZE],
            |r| {
                Ok(json!({
                    "revision":r.get::<_,i64>(0)?, "run_id":r.get::<_,String>(1)?,
                    "request_id":r.get::<_,String>(2)?, "body":r.get::<_,String>(3)?
                }))
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(
        json!({"workflow_revision":workflow_revision,"state":state,"through":through,"entries":entries}),
    )
}

impl Store {
    pub fn edit_prompt(
        &mut self,
        key: &str,
        item: Uuid,
        edit: EditPrompt,
    ) -> Result<PromptVersion> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        match (edit.workflow_revision, &edit.state) {
            (Some(revision), Some(state)) => validate_state(&self.db, revision, state)?,
            (None, None) => (),
            _ => {
                return Err(Error::Invalid(
                    "state scope requires a workflow revision and state ID",
                ));
            }
        }
        if edit.name.trim().is_empty()
            || edit.name.len() > 128
            || edit
                .body
                .as_ref()
                .is_some_and(|s| s.trim().is_empty() || s.len() > BODY_LIMIT)
        {
            return Err(Error::Invalid("invalid prompt name or body length"));
        }
        let tx = self.db.transaction()?;
        let id = item.to_string();
        let current: i64 = tx.query_row(
            "SELECT coalesce(max(revision),0) FROM prompt_versions WHERE item=?",
            [&id],
            |r| r.get(0),
        )?;
        if current != edit.base_revision {
            return Err(Error::Conflict("stale prompt revision"));
        }
        if current == 0 && edit.body.is_none() {
            return Err(Error::Invalid("new prompt requires a body"));
        }
        let revision = current
            .checked_add(1)
            .ok_or(Error::Conflict("prompt revision exhausted"))?;
        tx.execute(
            "INSERT INTO prompt_versions(item,revision,workflow_revision,state,name,body) VALUES(?,?,?,?,?,?)",
            params![
                id,
                revision,
                edit.workflow_revision,
                edit.state.as_ref().map(WorkflowStateId::as_str),
                edit.name,
                edit.body
            ],
        )?;
        tx.execute(
            "DELETE FROM routing_holds WHERE reason='guidance_too_large'",
            [],
        )?;
        tx.commit()?;
        Ok(PromptVersion { item, revision })
    }

    pub fn prompt(&self, key: &str, item: Uuid, revision: Option<i64>) -> Result<Value> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        self.db.query_row("SELECT revision,state,name,body,workflow_revision FROM prompt_versions WHERE item=?1 AND
            (?2 IS NULL OR revision=?2) ORDER BY revision DESC LIMIT 1",params![item.to_string(),revision],|r| Ok(json!({
                "item":item,"revision":r.get::<_,i64>(0)?,"state":r.get::<_,Option<String>>(1)?,
                "workflow_revision":r.get::<_,Option<u32>>(4)?, "name":r.get::<_,String>(2)?,"body":r.get::<_,Option<String>>(3)?
            }))).optional()?.ok_or(Error::Invalid("unknown prompt revision"))
    }

    pub fn owner_journal(
        &self,
        key: &str,
        workflow_revision: u32,
        state: WorkflowStateId,
        after: i64,
    ) -> Result<Value> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        validate_state(&self.db, workflow_revision, &state)?;
        page(
            &self.db,
            workflow_revision,
            &state,
            journal_head(&self.db, workflow_revision, &state)?,
            after,
        )
    }

    pub fn frozen_journal(
        &mut self,
        id: Uuid,
        key: &str,
        execution: Uuid,
        after: i64,
    ) -> Result<Value> {
        self.with_run(id, key, RunAccess::Report(execution), |tx, run, _| {
            run.running()?;
            let launch: Launch = serde_json::from_str(&run.launch)?;
            page(
                tx,
                launch.workflow_revision,
                &launch.workflow_state,
                launch.journal_revision.ok_or(Error::Unauthorized)?,
                after,
            )
        })
    }

    pub fn append_journal(&mut self, id: Uuid, key: &str, req: JournalAppend) -> Result<Value> {
        self.with_run(id, key, RunAccess::Report(req.execution_id), |tx, run, _| {
            run.running()?;
            let request = req.request_id.to_string();
            let launch: Launch = serde_json::from_str(&run.launch)?;
            launch.journal_revision.ok_or(Error::Unauthorized)?;
            let state = launch.workflow_state;
            let existing = tx
                .query_row(
                    "SELECT revision,body FROM journal_entries WHERE run_id=? AND request_id=?",
                    params![run.id, request],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
                )
                .optional()?;
            let revision = if let Some((revision, body)) = existing {
                if req.body != body {
                    return Err(Error::Conflict(
                        "request ID already used for different journal text",
                    ));
                }
                revision
            } else {
                if req.body.trim().is_empty() || req.body.len() > BODY_LIMIT {
                    return Err(Error::Invalid(
                        "expected nonblank journal text of at most 8192 bytes",
                    ));
                }
                let revision = journal_head(tx, launch.workflow_revision, &state)?
                    .checked_add(1)
                    .ok_or(Error::Conflict("journal revision exhausted"))?;
                tx.execute(
                    "INSERT INTO journal_entries(workflow_revision,state,revision,run_id,request_id,body)
                     VALUES(?,?,?,?,?,?)",
                    params![launch.workflow_revision,state.as_str(), revision, run.id, request, req.body],
                )?;
                revision
            };
            Ok(json!({
                "workflow_revision":launch.workflow_revision,"state":state, "revision":revision, "run_id":id, "request_id":req.request_id
            }))
        })
    }
}
