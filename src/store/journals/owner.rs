use super::*;

#[derive(serde::Serialize)]
pub(crate) struct JournalVersionMetadata {
    version: i64,
    activity_sequence: i64,
    operation: String,
    actor: String,
    request_id: Uuid,
    base_version: Option<i64>,
}

#[derive(serde::Serialize)]
pub(crate) struct JournalPage {
    project_id: String,
    state_id: Uuid,
    through_version: i64,
    versions: Vec<JournalVersionMetadata>,
    next_cursor: Option<String>,
}

fn owner_project(db: &Connection) -> Result<String> {
    Ok(db.query_row("SELECT id FROM configured_project", [], |row| row.get(0))?)
}

fn current_state(db: &Connection, state: Uuid) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM current_workflow_states WHERE id=?)",
        [canonical_uuid(state)],
        |row| row.get(0),
    )?)
}

fn fresh_owner_write(tx: &Transaction<'_>, state: Uuid) -> Result<()> {
    restore::allow_work(tx)?;
    if !current_state(tx, state)? {
        return Err(Error::Invalid("unknown current workflow state"));
    }
    Ok(())
}

fn live_version(db: &Connection, project: &str, state: Uuid) -> Result<i64> {
    validate_state_id(state).map_err(Error::Invalid)?;
    let version = db
        .query_row(
            "SELECT version FROM journals WHERE project_id=? AND state_id=?",
            params![project, canonical_uuid(state)],
            |row| row.get(0),
        )
        .optional()?;
    match version {
        Some(version) => Ok(version),
        None if current_state(db, state)? => Ok(0),
        None => Err(Error::Missing),
    }
}

fn history_bounds(cursor: Option<&str>, state: Uuid, live: i64) -> Result<(i64, i64)> {
    let Some(cursor) = cursor else {
        return Ok((live, 0));
    };
    let invalid = || Error::Invalid("invalid journal history cursor");
    let (scope, cursor) = cursor.split_once(':').ok_or_else(invalid)?;
    if parse_canonical_uuid(scope) != Some(state) {
        return Err(invalid());
    }
    let (through, after) = cursor.split_once(':').ok_or_else(invalid)?;
    let through = through.parse().map_err(|_| invalid())?;
    let after = after.parse().map_err(|_| invalid())?;
    if after < 1 || after >= through || through > live {
        return Err(invalid());
    }
    Ok((through, after))
}

impl Store {
    pub(crate) fn owner_live_journal(&self, key: &str, state: Uuid) -> Result<LiveJournal> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        let project = owner_project(&self.db)?;
        let journal = read_journal(&self.db, &project, state)?;
        if journal.version == 0 && !current_state(&self.db, state)? {
            return Err(Error::Missing);
        }
        Ok(journal)
    }

    pub(crate) fn owner_journal_version(
        &self,
        key: &str,
        state: Uuid,
        version: i64,
    ) -> Result<JournalVersionRecord> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        let project = owner_project(&self.db)?;
        read_journal_version(&self.db, &project, state, version)
    }

    pub(crate) fn owner_journal_history(
        &self,
        key: &str,
        state: Uuid,
        cursor: Option<&str>,
    ) -> Result<JournalPage> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        let project_id = owner_project(&self.db)?;
        let live = live_version(&self.db, &project_id, state)?;
        let (through_version, after) = history_bounds(cursor, state, live)?;
        let mut query = self.db.prepare(
            "SELECT version, activity_sequence, operation, actor, request_id, base_version
             FROM journal_versions
             WHERE project_id=? AND state_id=? AND version>? AND version<=?
             ORDER BY version LIMIT ?",
        )?;
        let mut rows = query.query(params![
            project_id,
            canonical_uuid(state),
            after,
            through_version,
            JOURNAL_PAGE_LIMIT + 1
        ])?;
        let mut versions = Vec::with_capacity(JOURNAL_PAGE_LIMIT);
        let mut next_cursor = None;
        while let Some(row) = rows.next()? {
            if versions.len() == JOURNAL_PAGE_LIMIT {
                next_cursor = versions.last().map(|version: &JournalVersionMetadata| {
                    format!("{state}:{through_version}:{}", version.version)
                });
                break;
            }
            versions.push(JournalVersionMetadata {
                version: row.get(0)?,
                activity_sequence: row.get(1)?,
                operation: row.get(2)?,
                actor: row.get(3)?,
                request_id: parse_stored_uuid(&row.get::<_, String>(4)?)?,
                base_version: row.get(5)?,
            });
        }
        Ok(JournalPage {
            project_id,
            state_id: state,
            through_version,
            versions,
            next_cursor,
        })
    }

    pub(crate) fn owner_append_journal(
        &mut self,
        key: &str,
        state_id: Uuid,
        request_id: Uuid,
        entry: String,
    ) -> Result<JournalWriteReceipt> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let receipt = append_in(
            &tx,
            JournalAppendRequest {
                project_id: owner_project(&tx)?,
                state_id,
                actor: "user".into(),
                request_id,
                entry,
            },
            || fresh_owner_write(&tx, state_id),
        )?;
        tx.commit()?;
        Ok(receipt)
    }

    pub(crate) fn owner_rewrite_journal(
        &mut self,
        key: &str,
        state_id: Uuid,
        request_id: Uuid,
        base_version: i64,
        body: String,
    ) -> Result<JournalWriteReceipt> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let receipt = rewrite_in(
            &tx,
            JournalRewriteRequest {
                project_id: owner_project(&tx)?,
                state_id,
                actor: "user".into(),
                request_id,
                base_version,
                body,
            },
            || fresh_owner_write(&tx, state_id),
        )?;
        tx.commit()?;
        Ok(receipt)
    }
}
