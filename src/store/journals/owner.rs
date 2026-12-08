use super::*;
use project_maintenance::{Capability, Maintainer, authorize_project_read};

#[derive(serde::Serialize, ts_rs::TS)]
pub(crate) struct JournalVersionMetadata {
    version: i64,
    activity_sequence: i64,
    operation: String,
    actor: String,
    request_id: Uuid,
    base_version: Option<i64>,
}

#[derive(serde::Serialize, ts_rs::TS)]
pub(crate) struct JournalPage {
    project_id: String,
    state_id: Uuid,
    through_version: i64,
    versions: Vec<JournalVersionMetadata>,
    next_cursor: Option<String>,
}

fn current_state(db: &Connection, state: Uuid) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM current_workflow_states WHERE id=?)",
        [canonical_uuid(state)],
        |row| row.get(0),
    )?)
}

fn fresh_write(tx: &Transaction<'_>, project: &str, state: Uuid) -> Result<()> {
    project_archive::allow_write(tx, project)?;
    restore::allow_work(tx)?;
    if !current_state(tx, state)? {
        return Err(Error::Invalid("unknown current workflow state"));
    }
    Ok(())
}

fn live_version(db: &Connection, project: &str, state: Uuid, member: bool) -> Result<i64> {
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
        // An integration may read the scoped journal, not discover states in
        // other projects. Do not consult the instance's workflows on a miss.
        None if !member || current_state(db, state)? => Ok(0),
        None => Err(Error::Missing),
    }
}

fn history_bounds(
    db: &Connection,
    project_id: &str,
    state: Uuid,
    cursor: Option<&str>,
    live: i64,
) -> Result<(i64, i64)> {
    let Some(cursor) = cursor else {
        return Ok((live, 0));
    };
    let invalid = || Error::Invalid("invalid journal history cursor");
    let (project, cursor) = cursor.split_once(':').ok_or_else(invalid)?;
    let (scope, cursor) = cursor.split_once(':').ok_or_else(invalid)?;
    if project != project_id || parse_canonical_uuid(scope) != Some(state) {
        return Err(invalid());
    }
    let (through, sequence) = cursor.split_once(':').ok_or_else(invalid)?;
    let through: i64 = through.parse().map_err(|_| invalid())?;
    let sequence: i64 = sequence.parse().map_err(|_| invalid())?;
    if through > live {
        return Err(invalid());
    }
    // The globally unique sequence identifies one version, even when journals
    // in different projects share a state and have identical version bounds.
    let after: i64 = db
        .query_row(
            "SELECT version FROM journal_versions
             WHERE activity_sequence=? AND project_id=? AND state_id=?",
            params![sequence, project_id, canonical_uuid(state)],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(invalid)?;
    if after >= through {
        return Err(invalid());
    }
    Ok((through, after))
}

impl Store {
    pub(crate) fn owner_live_journal(
        &self,
        key: &str,
        project: &str,
        state: Uuid,
    ) -> Result<LiveJournal> {
        let tx = self.db.unchecked_transaction()?;
        let member =
            authorize_project_read(&tx, &self.keys, key, Some(project), Capability::Journal)?;
        let journal = read_journal(&tx, project, state)?;
        if journal.version == 0 && member && !current_state(&tx, state)? {
            return Err(Error::Missing);
        }
        Ok(journal)
    }

    pub(crate) fn owner_journal_version(
        &self,
        key: &str,
        project: &str,
        state: Uuid,
        version: i64,
    ) -> Result<JournalVersionRecord> {
        let tx = self.db.unchecked_transaction()?;
        authorize_project_read(&tx, &self.keys, key, Some(project), Capability::Journal)?;
        read_journal_version(&tx, project, state, version)
    }

    pub(crate) fn owner_journal_history(
        &self,
        key: &str,
        project: &str,
        state: Uuid,
        cursor: Option<&str>,
    ) -> Result<JournalPage> {
        let tx = self.db.unchecked_transaction()?;
        let member =
            authorize_project_read(&tx, &self.keys, key, Some(project), Capability::Journal)?;
        Self::journal_history_in(&tx, project, state, cursor, member)
    }

    fn journal_history_in(
        db: &Connection,
        project_id: &str,
        state: Uuid,
        cursor: Option<&str>,
        member: bool,
    ) -> Result<JournalPage> {
        let live = live_version(db, project_id, state, member)?;
        let (through_version, after) = history_bounds(db, project_id, state, cursor, live)?;
        let mut query = db.prepare(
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
                    format!(
                        "{project_id}:{state}:{through_version}:{}",
                        version.activity_sequence
                    )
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
            project_id: project_id.to_owned(),
            state_id: state,
            through_version,
            versions,
            next_cursor,
        })
    }

    pub(crate) fn owner_append_journal(
        &mut self,
        key: &str,
        project: &str,
        state_id: Uuid,
        request_id: Uuid,
        entry: String,
    ) -> Result<JournalWriteReceipt> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let writer =
            Maintainer::authorize(&tx, &self.keys, key, Some(project), Capability::Journal)?;
        let before = if writer.integration() {
            activity::high_water(&tx)?
        } else {
            0
        };
        let receipt = append_in(
            &tx,
            JournalAppendRequest {
                project_id: project.to_owned(),
                state_id,
                actor: writer.actor().into(),
                request_id,
                entry,
            },
            || fresh_write(&tx, project, state_id),
        )?;
        writer.record_journal(&tx, before, receipt.activity_sequence)?;
        tx.commit()?;
        Ok(receipt)
    }

    pub(crate) fn owner_rewrite_journal(
        &mut self,
        key: &str,
        project: &str,
        state_id: Uuid,
        request_id: Uuid,
        base_version: i64,
        body: String,
    ) -> Result<JournalWriteReceipt> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let writer =
            Maintainer::authorize(&tx, &self.keys, key, Some(project), Capability::Journal)?;
        let before = if writer.integration() {
            activity::high_water(&tx)?
        } else {
            0
        };
        let receipt = rewrite_in(
            &tx,
            JournalRewriteRequest {
                project_id: project.to_owned(),
                state_id,
                actor: writer.actor().into(),
                request_id,
                base_version,
                body,
            },
            || fresh_write(&tx, project, state_id),
        )?;
        writer.record_journal(&tx, before, receipt.activity_sequence)?;
        tx.commit()?;
        Ok(receipt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_history_rejects_foreign_anchors_at_equal_version_bounds() -> anyhow::Result<()> {
        const OWNER: &str = "test-user";
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let project = agent_work::PROJECT;
        let state = parse_canonical_uuid(WorkflowStateId::IMPLEMENT.as_str()).unwrap();
        store.db.execute(
            "INSERT INTO projects(id,name,default_workflow_id)
             SELECT 'sibling','sibling',default_workflow_id FROM projects WHERE id=?",
            [&project],
        )?;
        for _ in 0..=JOURNAL_PAGE_LIMIT {
            store.owner_append_journal(
                OWNER,
                project,
                state,
                Uuid::new_v4(),
                "local entry".into(),
            )?;
            store.owner_append_journal(
                OWNER,
                "sibling",
                state,
                Uuid::new_v4(),
                "sibling entry".into(),
            )?;
        }

        let local = store.owner_journal_history(OWNER, project, state, None)?;
        let sibling = store.owner_journal_history(OWNER, "sibling", state, None)?;
        assert_eq!(local.through_version, sibling.through_version);
        assert_eq!(
            local.versions.last().unwrap().version,
            sibling.versions.last().unwrap().version
        );
        let local_cursor = local.next_cursor.as_deref().unwrap();
        let sibling_cursor = sibling.next_cursor.as_deref().unwrap();
        let invalid = |cursor| {
            matches!(
                store.owner_journal_history(OWNER, project, state, Some(cursor)),
                Err(Error::Invalid("invalid journal history cursor"))
            )
        };
        assert!(invalid(sibling_cursor));
        let relabelled = sibling_cursor.replacen("sibling:", &format!("{project}:"), 1);
        assert_ne!(sibling_cursor, relabelled);
        assert!(invalid(&relabelled));
        assert!(matches!(
            store.owner_journal_history("test-runner", project, state, Some(local_cursor)),
            Err(Error::Unauthorized)
        ));

        let sibling_rest =
            store.owner_journal_history(OWNER, "sibling", state, Some(sibling_cursor))?;
        store.owner_append_journal(OWNER, project, state, Uuid::new_v4(), "after cutoff".into())?;
        let rest = store.owner_journal_history(OWNER, project, state, Some(local_cursor))?;
        assert_eq!(rest.project_id, project);
        assert_eq!(rest.through_version, local.through_version);
        assert_eq!(rest.versions.len(), 1);
        assert_eq!(rest.versions[0].version, local.through_version);
        assert_ne!(
            rest.versions[0].activity_sequence,
            sibling_rest.versions[0].activity_sequence
        );
        assert!(rest.next_cursor.is_none());
        Ok(())
    }
}
