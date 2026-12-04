//! Scoped prompt versions and append-only evidence for the single tracer project.
use super::*;

const BODY_LIMIT: usize = 8192;
const PAGE_SIZE: usize = 8;
const PROMPT_PAGE_SIZE: usize = 32;

fn current_scope(db: &Connection, revision: u32, state: &WorkflowStateId) -> Result<String> {
    db.query_row(
        "SELECT workflow_id FROM current_workflow_states WHERE revision=? AND id=?",
        params![revision, state.as_str()],
        |row| row.get(0),
    )
    .optional()?
    .ok_or(Error::Invalid("unknown current workflow state"))
}

#[cfg(test)]
fn launch_scope(db: &Connection, launch: &Launch) -> Result<String> {
    db.query_row(
        "SELECT workflow_id FROM workflow_definitions WHERE revision=?",
        [launch.workflow_revision],
        |row| row.get(0),
    )
    .optional()?
    .ok_or(Error::Invalid("unknown launch workflow"))
}

#[cfg(test)]
pub(super) fn resolve(
    db: &Connection,
    base: &str,
    workflow_id: &str,
    state: &WorkflowStateId,
) -> Result<Option<(String, Vec<PromptVersion>)>> {
    let mut query = db.prepare(
        "SELECT v.item,v.revision,v.body FROM prompt_versions first
         JOIN prompt_versions v ON first.item=v.item AND v.revision=(
            SELECT max(revision) FROM prompt_versions WHERE item=first.item)
         WHERE first.revision=1 AND v.body IS NOT NULL AND v.state IS ? AND v.workflow_id IS ?
         ORDER BY first.sequence",
    )?;
    let mut text = base.to_owned();
    let mut versions = Vec::new();
    for scope in [None, Some(state.as_str())] {
        let mut rows = query.query(params![scope, scope.map(|_| workflow_id)])?;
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
    workflow_id: &str,
    state: &WorkflowStateId,
) -> Result<i64> {
    Ok(db.query_row(
        "SELECT coalesce(max(revision),0) FROM journal_entries WHERE workflow_id=? AND state=?",
        params![workflow_id, state.as_str()],
        |r| r.get(0),
    )?)
}

fn page(
    db: &Connection,
    workflow_id: &str,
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
        WHERE workflow_id=? AND state=? AND revision>? AND revision<=? ORDER BY revision LIMIT ?",
    )?;
    let entries = stmt
        .query_map(
            params![workflow_id, state.as_str(), after, through, PAGE_SIZE],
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
        let tx = self.db.transaction()?;
        let workflow_id = match (edit.workflow_revision, &edit.state) {
            (Some(revision), Some(state)) => Some(current_scope(&tx, revision, state)?),
            (None, None) => None,
            _ => {
                return Err(Error::Invalid(
                    "state scope requires a workflow revision and state ID",
                ));
            }
        };
        if edit.name.trim().is_empty()
            || edit.name.len() > 128
            || edit
                .body
                .as_ref()
                .is_some_and(|s| s.trim().is_empty() || s.len() > BODY_LIMIT)
        {
            return Err(Error::Invalid("invalid prompt name or body length"));
        }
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
            "INSERT INTO prompt_versions(item,revision,workflow_id,state,name,body) VALUES(?,?,?,?,?,?)",
            params![
                id,
                revision,
                workflow_id,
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

    pub fn prompts(&self, key: &str, cursor: Option<&str>) -> Result<Value> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        let (after, through) = match cursor {
            Some(cursor) => {
                let (after, through) = cursor
                    .split_once('.')
                    .filter(|(after, through)| {
                        [after, through].iter().all(|part| {
                            !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())
                        })
                    })
                    .and_then(|(after, through)| {
                        Some((after.parse::<i64>().ok()?, through.parse::<i64>().ok()?))
                    })
                    .ok_or(Error::Invalid("invalid prompt cursor"))?;
                let valid = after > 0 && after < through && self.db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM prompt_versions WHERE sequence=?1 AND revision=1)
                        AND EXISTS(SELECT 1 FROM prompt_versions WHERE sequence=?2)",
                    params![after, through], |row| row.get::<_, bool>(0),
                )?;
                if !valid {
                    return Err(Error::Invalid("cursor outside prompt snapshot"));
                }
                (after, through)
            }
            None => (
                0,
                self.db.query_row(
                    "SELECT coalesce(max(sequence),0) FROM prompt_versions",
                    [],
                    |row| row.get::<_, i64>(0),
                )?,
            ),
        };
        let mut stmt = self.db.prepare(
            "SELECT first.sequence,v.item,v.revision,h.revision,v.state,v.name,v.body IS NULL
             FROM prompt_versions first
             JOIN prompt_versions v ON v.item=first.item AND v.revision=(
                 SELECT revision FROM prompt_versions
                 WHERE item=first.item AND sequence<=?2 ORDER BY revision DESC LIMIT 1
             )
             LEFT JOIN workflow_heads h ON h.id=v.workflow_id
             WHERE first.revision=1 AND first.sequence>?1 AND first.sequence<=?2
             ORDER BY first.sequence LIMIT ?3",
        )?;
        let mut rows = stmt.query(params![after, through, PROMPT_PAGE_SIZE + 1])?;
        let mut items = Vec::new();
        let mut last = after;
        let mut next_cursor = None;
        while let Some(row) = rows.next()? {
            if items.len() == PROMPT_PAGE_SIZE {
                next_cursor = Some(format!("{last}.{through}"));
                break;
            }
            last = row.get(0)?;
            items.push(json!({
                "item":row.get::<_, String>(1)?,"revision":row.get::<_, i64>(2)?,
                "workflow_revision":row.get::<_, Option<u32>>(3)?,
                "state":row.get::<_, Option<String>>(4)?,"name":row.get::<_, String>(5)?,
                "retired":row.get::<_, bool>(6)?
            }));
        }
        Ok(json!({"next_cursor": next_cursor, "items": items}))
    }

    pub fn prompt(&self, key: &str, item: Uuid, revision: Option<i64>) -> Result<Value> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        self.db.query_row("SELECT v.revision,v.state,v.name,v.body,h.revision FROM prompt_versions v
            LEFT JOIN workflow_heads h ON h.id=v.workflow_id WHERE v.item=?1 AND
            (?2 IS NULL OR v.revision=?2) ORDER BY v.revision DESC LIMIT 1",params![item.to_string(),revision],|r| Ok(json!({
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
        let workflow_id = current_scope(&self.db, workflow_revision, &state)?;
        page(
            &self.db,
            &workflow_id,
            workflow_revision,
            &state,
            journal_head(&self.db, &workflow_id, &state)?,
            after,
        )
    }

    #[cfg(test)]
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
                &launch_scope(tx, &launch)?,
                launch.workflow_revision,
                &launch.workflow_state,
                launch.journal_revision.ok_or(Error::Unauthorized)?,
                after,
            )
        })
    }

    #[cfg(test)]
    pub fn append_journal(&mut self, id: Uuid, key: &str, req: JournalAppend) -> Result<Value> {
        self.with_run(id, key, RunAccess::Report(req.execution_id), |tx, run, _| {
            run.running()?;
            let request = req.request_id.to_string();
            let launch: Launch = serde_json::from_str(&run.launch)?;
            launch.journal_revision.ok_or(Error::Unauthorized)?;
            let workflow_id = launch_scope(tx, &launch)?;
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
                run.current_entry(tx)?;
                if req.body.trim().is_empty() || req.body.len() > BODY_LIMIT {
                    return Err(Error::Invalid(
                        "expected nonblank journal text of at most 8192 bytes",
                    ));
                }
                let revision = journal_head(tx, &workflow_id, &state)?
                    .checked_add(1)
                    .ok_or(Error::Conflict("journal revision exhausted"))?;
                tx.execute(
                    "INSERT INTO journal_entries(workflow_id,state,revision,run_id,request_id,body)
                     VALUES(?,?,?,?,?,?)",
                    params![workflow_id,state.as_str(), revision, run.id, request, req.body],
                )?;
                revision
            };
            Ok(json!({
                "workflow_revision":launch.workflow_revision,"state":state, "revision":revision, "run_id":id, "request_id":req.request_id
            }))
        })
    }
}
