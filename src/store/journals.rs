//! Live versioned journals per project and workflow state.

pub(crate) mod owner;

use super::*;
use rusqlite::TransactionBehavior;
use shunt::context::{
    JOURNAL_BODY_LIMIT, canonical_uuid, parse_canonical_uuid, validate_actor, validate_id,
    validate_journal_entry, validate_journal_rewrite_body, validate_state_id, validate_uuid,
};

const JOURNAL_PAGE_LIMIT: usize = 32;

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct JournalAppendRequest {
    pub project_id: String,
    pub state_id: Uuid,
    pub actor: String,
    pub request_id: Uuid,
    pub entry: String,
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct JournalRewriteRequest {
    pub project_id: String,
    pub state_id: Uuid,
    pub actor: String,
    pub request_id: Uuid,
    pub base_version: i64,
    pub body: String,
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, ts_rs::TS)]
pub(crate) struct JournalWriteReceipt {
    pub project_id: String,
    pub state_id: Uuid,
    pub version: i64,
    pub activity_sequence: i64,
    pub request_id: Uuid,
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, ts_rs::TS)]
pub(crate) struct LiveJournal {
    pub project_id: String,
    pub state_id: Uuid,
    pub version: i64,
    pub activity_sequence: Option<i64>,
    pub body: String,
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, ts_rs::TS)]
pub(crate) struct JournalVersionRecord {
    pub project_id: String,
    pub state_id: Uuid,
    pub version: i64,
    pub activity_sequence: i64,
    pub operation: String,
    pub actor: String,
    pub request_id: Uuid,
    pub base_version: Option<i64>,
    pub appended_entry: Option<String>,
    pub body: String,
}

fn parse_stored_uuid(value: &str) -> Result<Uuid> {
    parse_canonical_uuid(value).ok_or(Error::Invalid("invalid stored identifier"))
}

#[allow(dead_code)]
pub(crate) fn read_journal(
    db: &Connection,
    project_id: &str,
    state_id: Uuid,
) -> Result<LiveJournal> {
    validate_id(project_id, "invalid project ID").map_err(Error::Invalid)?;
    validate_state_id(state_id).map_err(Error::Invalid)?;
    let state_str = canonical_uuid(state_id);
    let existing: Option<(i64, i64, String)> = db
        .query_row(
            "SELECT version, activity_sequence, body FROM journals WHERE project_id=? AND state_id=?",
            params![project_id, state_str],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    match existing {
        Some((version, activity_sequence, body)) => Ok(LiveJournal {
            project_id: project_id.to_owned(),
            state_id,
            version,
            activity_sequence: Some(activity_sequence),
            body,
        }),
        None => Ok(LiveJournal {
            project_id: project_id.to_owned(),
            state_id,
            version: 0,
            activity_sequence: None,
            body: String::new(),
        }),
    }
}

fn decode_journal_version(
    project_id: &str,
    state_id: Uuid,
    row: &rusqlite::Row<'_>,
) -> Result<JournalVersionRecord> {
    Ok(JournalVersionRecord {
        project_id: project_id.to_owned(),
        state_id,
        version: row.get(0)?,
        activity_sequence: row.get(1)?,
        operation: row.get(2)?,
        actor: row.get(3)?,
        request_id: parse_stored_uuid(&row.get::<_, String>(4)?)?,
        base_version: row.get(5)?,
        appended_entry: row.get(6)?,
        body: row.get(7)?,
    })
}

#[allow(dead_code)]
pub(crate) fn read_journal_version(
    db: &Connection,
    project_id: &str,
    state_id: Uuid,
    version: i64,
) -> Result<JournalVersionRecord> {
    validate_id(project_id, "invalid project ID").map_err(Error::Invalid)?;
    validate_state_id(state_id).map_err(Error::Invalid)?;
    if version < 1 {
        return Err(Error::Invalid("journal version must be positive"));
    }
    db.query_row(
        "SELECT version, activity_sequence, operation, actor, request_id, base_version, appended_entry, body
         FROM journal_versions
         WHERE project_id=? AND state_id=? AND version=?",
        params![project_id, canonical_uuid(state_id), version],
        |row| Ok(decode_journal_version(project_id, state_id, row)),
    )
    .optional()?
    .transpose()?
    .ok_or(Error::Missing)
}

#[allow(dead_code)]
pub(crate) fn list_journal_versions(
    db: &Connection,
    project_id: &str,
    state_id: Uuid,
    after_version: i64,
    limit: usize,
) -> Result<Vec<JournalVersionRecord>> {
    validate_id(project_id, "invalid project ID").map_err(Error::Invalid)?;
    validate_state_id(state_id).map_err(Error::Invalid)?;
    if after_version < 0 {
        return Err(Error::Invalid("journal version cursor must be nonnegative"));
    }
    if !(1..=JOURNAL_PAGE_LIMIT).contains(&limit) {
        return Err(Error::Invalid("journal version page limit must be 1 to 32"));
    }
    let mut stmt = db.prepare(
        "SELECT version, activity_sequence, operation, actor, request_id, base_version, appended_entry, body
         FROM journal_versions
         WHERE project_id=?1 AND state_id=?2 AND version>?3
         ORDER BY version
         LIMIT ?4",
    )?;
    let mut rows = stmt.query(params![
        project_id,
        canonical_uuid(state_id),
        after_version,
        limit
    ])?;
    let mut records = Vec::new();
    while let Some(row) = rows.next()? {
        records.push(decode_journal_version(project_id, state_id, row)?);
    }
    Ok(records)
}

#[allow(dead_code)]
pub(crate) fn append_journal(
    db: &mut Connection,
    req: JournalAppendRequest,
) -> Result<JournalWriteReceipt> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let receipt = append_in(&tx, req, || Ok(()))?;
    tx.commit()?;
    Ok(receipt)
}

pub(super) fn append_in(
    tx: &Transaction<'_>,
    req: JournalAppendRequest,
    before_write: impl FnOnce() -> Result<()>,
) -> Result<JournalWriteReceipt> {
    validate_id(&req.project_id, "invalid project ID").map_err(Error::Invalid)?;
    validate_state_id(req.state_id).map_err(Error::Invalid)?;
    validate_actor(&req.actor).map_err(Error::Invalid)?;
    validate_uuid(req.request_id, "invalid journal request ID").map_err(Error::Invalid)?;

    let state_str = canonical_uuid(req.state_id);
    let request_id_str = canonical_uuid(req.request_id);

    struct ExistingAppend {
        version: i64,
        activity_sequence: i64,
        operation: String,
        actor: String,
        appended_entry: Option<String>,
    }
    let existing = tx
        .query_row(
            "SELECT version, activity_sequence, operation, actor, appended_entry
             FROM journal_versions
             WHERE project_id=? AND state_id=? AND request_id=?",
            params![req.project_id, state_str, request_id_str],
            |row| {
                Ok(ExistingAppend {
                    version: row.get(0)?,
                    activity_sequence: row.get(1)?,
                    operation: row.get(2)?,
                    actor: row.get(3)?,
                    appended_entry: row.get(4)?,
                })
            },
        )
        .optional()?;
    if let Some(existing) = existing {
        if existing.actor != req.actor
            || existing.operation != "append"
            || existing.appended_entry.as_deref() != Some(req.entry.as_str())
        {
            return Err(Error::Conflict(
                "request ID already used for a different journal write",
            ));
        }
        return Ok(JournalWriteReceipt {
            project_id: req.project_id,
            state_id: req.state_id,
            version: existing.version,
            activity_sequence: existing.activity_sequence,
            request_id: req.request_id,
        });
    }

    before_write()?;
    validate_journal_entry(&req.entry).map_err(Error::Invalid)?;

    let current: Option<(i64, String)> = tx
        .query_row(
            "SELECT version, body FROM journals WHERE project_id=? AND state_id=?",
            params![req.project_id, state_str],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let (current_version, current_body) = current.unwrap_or((0, String::new()));
    let next_version = current_version
        .checked_add(1)
        .ok_or(Error::Conflict("journal version exhausted"))?;

    let separator = if current_body.is_empty() { "" } else { "\n\n" };
    let new_body_len = current_body.len() + separator.len() + req.entry.len();
    if new_body_len > JOURNAL_BODY_LIMIT {
        return Err(Error::Conflict(
            "journal exceeds 65536 bytes; rewrite to compact",
        ));
    }
    let mut new_body = String::with_capacity(new_body_len);
    new_body.push_str(&current_body);
    new_body.push_str(separator);
    new_body.push_str(&req.entry);

    let activity_sequence = activity::record_instance_event(tx, "journal_updated", &req.actor)?;

    if current_version == 0 {
        tx.execute(
            "INSERT INTO journals(project_id, state_id, version, activity_sequence, body)
             VALUES(?, ?, 1, ?, ?)",
            params![req.project_id, state_str, activity_sequence, new_body],
        )?;
    } else {
        let updated = tx.execute(
            "UPDATE journals
             SET version=?1, activity_sequence=?2, body=?3
             WHERE project_id=?4 AND state_id=?5 AND version=?6",
            params![
                next_version,
                activity_sequence,
                new_body,
                req.project_id,
                state_str,
                current_version
            ],
        )?;
        if updated != 1 {
            return Err(Error::Conflict("stale journal version"));
        }
    }

    tx.execute(
        "INSERT INTO journal_versions(
             project_id, state_id, version, activity_sequence, operation, actor,
             request_id, base_version, appended_entry, body
         ) VALUES(?, ?, ?, ?, 'append', ?, ?, NULL, ?, ?)",
        params![
            req.project_id,
            state_str,
            next_version,
            activity_sequence,
            req.actor,
            request_id_str,
            req.entry,
            new_body,
        ],
    )?;

    Ok(JournalWriteReceipt {
        project_id: req.project_id,
        state_id: req.state_id,
        version: next_version,
        activity_sequence,
        request_id: req.request_id,
    })
}

#[allow(dead_code)]
pub(crate) fn rewrite_journal(
    db: &mut Connection,
    req: JournalRewriteRequest,
) -> Result<JournalWriteReceipt> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let receipt = rewrite_in(&tx, req, || Ok(()))?;
    tx.commit()?;
    Ok(receipt)
}

pub(super) fn rewrite_in(
    tx: &Transaction<'_>,
    req: JournalRewriteRequest,
    before_write: impl FnOnce() -> Result<()>,
) -> Result<JournalWriteReceipt> {
    validate_id(&req.project_id, "invalid project ID").map_err(Error::Invalid)?;
    validate_state_id(req.state_id).map_err(Error::Invalid)?;
    validate_actor(&req.actor).map_err(Error::Invalid)?;
    validate_uuid(req.request_id, "invalid journal request ID").map_err(Error::Invalid)?;
    if req.base_version < 0 {
        return Err(Error::Invalid("journal base version must be nonnegative"));
    }

    let state_str = canonical_uuid(req.state_id);
    let request_id_str = canonical_uuid(req.request_id);

    struct ExistingRewrite {
        version: i64,
        activity_sequence: i64,
        operation: String,
        actor: String,
        base_version: Option<i64>,
        body: String,
    }
    let existing = tx
        .query_row(
            "SELECT version, activity_sequence, operation, actor, base_version, body
             FROM journal_versions
             WHERE project_id=? AND state_id=? AND request_id=?",
            params![req.project_id, state_str, request_id_str],
            |row| {
                Ok(ExistingRewrite {
                    version: row.get(0)?,
                    activity_sequence: row.get(1)?,
                    operation: row.get(2)?,
                    actor: row.get(3)?,
                    base_version: row.get(4)?,
                    body: row.get(5)?,
                })
            },
        )
        .optional()?;
    if let Some(existing) = existing {
        if existing.actor != req.actor
            || existing.operation != "rewrite"
            || existing.base_version != Some(req.base_version)
            || existing.body != req.body
        {
            return Err(Error::Conflict(
                "request ID already used for a different journal write",
            ));
        }
        return Ok(JournalWriteReceipt {
            project_id: req.project_id,
            state_id: req.state_id,
            version: existing.version,
            activity_sequence: existing.activity_sequence,
            request_id: req.request_id,
        });
    }

    before_write()?;
    validate_journal_rewrite_body(&req.body, req.base_version).map_err(Error::Invalid)?;

    let current_version: i64 = tx
        .query_row(
            "SELECT version FROM journals WHERE project_id=? AND state_id=?",
            params![req.project_id, state_str],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0);
    if current_version != req.base_version {
        return Err(Error::Conflict("stale journal version"));
    }
    let next_version = current_version
        .checked_add(1)
        .ok_or(Error::Conflict("journal version exhausted"))?;

    let activity_sequence = activity::record_instance_event(tx, "journal_updated", &req.actor)?;

    if current_version == 0 {
        tx.execute(
            "INSERT INTO journals(project_id, state_id, version, activity_sequence, body)
             VALUES(?, ?, 1, ?, ?)",
            params![req.project_id, state_str, activity_sequence, req.body],
        )?;
    } else {
        let updated = tx.execute(
            "UPDATE journals
             SET version=?1, activity_sequence=?2, body=?3
             WHERE project_id=?4 AND state_id=?5 AND version=?6",
            params![
                next_version,
                activity_sequence,
                req.body,
                req.project_id,
                state_str,
                current_version
            ],
        )?;
        if updated != 1 {
            return Err(Error::Conflict("stale journal version"));
        }
    }

    tx.execute(
        "INSERT INTO journal_versions(
             project_id, state_id, version, activity_sequence, operation, actor,
             request_id, base_version, appended_entry, body
         ) VALUES(?, ?, ?, ?, 'rewrite', ?, ?, ?, NULL, ?)",
        params![
            req.project_id,
            state_str,
            next_version,
            activity_sequence,
            req.actor,
            request_id_str,
            req.base_version,
            req.body,
        ],
    )?;

    Ok(JournalWriteReceipt {
        project_id: req.project_id,
        state_id: req.state_id,
        version: next_version,
        activity_sequence,
        request_id: req.request_id,
    })
}

impl Store {
    pub(crate) fn agent_journal(&mut self, key: &str, run: Uuid, execution: Uuid) -> Result<Value> {
        self.agent_transaction(run, key, execution, |tx, run| {
            restore::allow_work(tx)?;
            let (project, state) = agents::agent_scope(tx, run)?;
            Ok(json!(read_journal(tx, &project, state)?))
        })
    }

    pub(crate) fn agent_append_journal(
        &mut self,
        key: &str,
        run: Uuid,
        execution: Uuid,
        request_id: Uuid,
        entry: String,
    ) -> Result<Value> {
        self.agent_transaction(run, key, execution, |tx, run| {
            restore::allow_work(tx)?;
            let (project_id, state_id) = agents::agent_scope(tx, run)?;
            Ok(json!(append_in(
                tx,
                JournalAppendRequest {
                    project_id,
                    state_id,
                    actor: run.into(),
                    request_id,
                    entry,
                },
                || Ok(()),
            )?))
        })
    }

    pub(crate) fn agent_rewrite_journal(
        &mut self,
        key: &str,
        run: Uuid,
        execution: Uuid,
        request_id: Uuid,
        base_version: i64,
        body: String,
    ) -> Result<Value> {
        self.agent_transaction(run, key, execution, |tx, run| {
            restore::allow_work(tx)?;
            let (project_id, state_id) = agents::agent_scope(tx, run)?;
            Ok(json!(rewrite_in(
                tx,
                JournalRewriteRequest {
                    project_id,
                    state_id,
                    actor: run.into(),
                    request_id,
                    base_version,
                    body,
                },
                || Ok(()),
            )?))
        })
    }
}

impl Store {
    #[allow(dead_code)]
    pub(crate) fn read_live_journal(
        &self,
        project_id: &str,
        state_id: Uuid,
    ) -> Result<LiveJournal> {
        read_journal(&self.db, project_id, state_id)
    }

    #[allow(dead_code)]
    pub(crate) fn read_journal_version(
        &self,
        project_id: &str,
        state_id: Uuid,
        version: i64,
    ) -> Result<JournalVersionRecord> {
        read_journal_version(&self.db, project_id, state_id, version)
    }

    #[allow(dead_code)]
    pub(crate) fn list_journal_versions(
        &self,
        project_id: &str,
        state_id: Uuid,
        after_version: i64,
        limit: usize,
    ) -> Result<Vec<JournalVersionRecord>> {
        list_journal_versions(&self.db, project_id, state_id, after_version, limit)
    }

    #[allow(dead_code)]
    pub(crate) fn append_live_journal(
        &mut self,
        req: JournalAppendRequest,
    ) -> Result<JournalWriteReceipt> {
        append_journal(&mut self.db, req)
    }

    #[allow(dead_code)]
    pub(crate) fn rewrite_live_journal(
        &mut self,
        req: JournalRewriteRequest,
    ) -> Result<JournalWriteReceipt> {
        rewrite_journal(&mut self.db, req)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shunt::workflow_graph::{State, StateCategory};
    use std::sync::Barrier;
    use std::thread;
    use std::time::Duration;

    const STATE_IMPLEMENT: Uuid = Uuid::from_u128(0x1111_2222_3333_4444_5555_6666_7777_8888);
    const STATE_CHECK: Uuid = Uuid::from_u128(0x2222_2222_3333_4444_5555_6666_7777_8888);

    fn test_store() -> Store {
        Store::open(
            Path::new(":memory:"),
            Keys::new(&"ab".repeat(32), "user", "runner", Some("sk-she-actor")).unwrap(),
            Err("no repository needed".into()),
            String::new(),
            None,
        )
        .unwrap()
    }

    fn open_file_connection(path: &Path) -> Connection {
        let db = Connection::open(path).unwrap();
        db.busy_timeout(Duration::from_secs(5)).unwrap();
        db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;")
            .unwrap();
        db
    }

    #[test]
    fn live_journal_supports_atomic_first_append_writer_bound_retries_rewrites_and_isolation() {
        let mut store = test_store();
        let state = State {
            id: STATE_IMPLEMENT,
            name: "Implement".into(),
            position: 1,
            category: StateCategory::Active,
        };

        let empty = store.read_live_journal("proj-a", state.id).unwrap();
        assert_eq!(empty.version, 0);
        assert_eq!(empty.activity_sequence, None);
        assert_eq!(empty.body, "");

        let first_req = Uuid::from_u128(1);
        let first = store
            .append_live_journal(JournalAppendRequest {
                project_id: "proj-a".into(),
                state_id: state.id,
                actor: "run:1".into(),
                request_id: first_req,
                entry: "first note".into(),
            })
            .unwrap();
        assert_eq!(first.version, 1);

        // Exact retry by the same actor returns original receipt; another actor or changed intent conflicts.
        assert_eq!(
            store
                .append_live_journal(JournalAppendRequest {
                    project_id: "proj-a".into(),
                    state_id: state.id,
                    actor: "run:1".into(),
                    request_id: first_req,
                    entry: "first note".into(),
                })
                .unwrap(),
            first
        );
        assert!(matches!(
            store.append_live_journal(JournalAppendRequest {
                project_id: "proj-a".into(),
                state_id: state.id,
                actor: "run:other".into(),
                request_id: first_req,
                entry: "first note".into(),
            }),
            Err(Error::Conflict(_))
        ));
        assert!(matches!(
            store.append_live_journal(JournalAppendRequest {
                project_id: "proj-a".into(),
                state_id: state.id,
                actor: "run:1".into(),
                request_id: first_req,
                entry: "altered note".into(),
            }),
            Err(Error::Conflict(_))
        ));

        let second = store
            .append_live_journal(JournalAppendRequest {
                project_id: "proj-a".into(),
                state_id: state.id,
                actor: "run:2".into(),
                request_id: Uuid::from_u128(2),
                entry: "second note".into(),
            })
            .unwrap();
        assert_eq!(second.version, 2);

        let live = store.read_live_journal("proj-a", state.id).unwrap();
        assert_eq!(live.version, 2);
        assert_eq!(live.activity_sequence, Some(second.activity_sequence));
        assert_eq!(live.body, "first note\n\nsecond note");

        // Another project or state remains independent.
        assert_eq!(
            store.read_live_journal("proj-b", state.id).unwrap().version,
            0
        );
        assert_eq!(
            store
                .read_live_journal("proj-a", STATE_CHECK)
                .unwrap()
                .version,
            0
        );

        // Stale rewrite rejected; matching base_version succeeds and binds retries to the writer.
        let rewrite_req = Uuid::from_u128(3);
        assert!(matches!(
            store.rewrite_live_journal(JournalRewriteRequest {
                project_id: "proj-a".into(),
                state_id: state.id,
                actor: "user:alice".into(),
                request_id: rewrite_req,
                base_version: 1,
                body: "compacted".into(),
            }),
            Err(Error::Conflict(_))
        ));
        let rewrite = store
            .rewrite_live_journal(JournalRewriteRequest {
                project_id: "proj-a".into(),
                state_id: state.id,
                actor: "user:alice".into(),
                request_id: rewrite_req,
                base_version: 2,
                body: "compacted summary".into(),
            })
            .unwrap();
        assert_eq!(rewrite.version, 3);
        assert_eq!(
            store
                .rewrite_live_journal(JournalRewriteRequest {
                    project_id: "proj-a".into(),
                    state_id: state.id,
                    actor: "user:alice".into(),
                    request_id: rewrite_req,
                    base_version: 2,
                    body: "compacted summary".into(),
                })
                .unwrap(),
            rewrite
        );
        assert!(matches!(
            store.rewrite_live_journal(JournalRewriteRequest {
                project_id: "proj-a".into(),
                state_id: state.id,
                actor: "user:bob".into(),
                request_id: rewrite_req,
                base_version: 2,
                body: "compacted summary".into(),
            }),
            Err(Error::Conflict(_))
        ));
        assert!(matches!(
            store.rewrite_live_journal(JournalRewriteRequest {
                project_id: "proj-a".into(),
                state_id: state.id,
                actor: "user:alice".into(),
                request_id: rewrite_req,
                base_version: 2,
                body: "different summary".into(),
            }),
            Err(Error::Conflict(_))
        ));

        // Clear via rewrite, then append cleanly without leading separator.
        let cleared = store
            .rewrite_live_journal(JournalRewriteRequest {
                project_id: "proj-a".into(),
                state_id: state.id,
                actor: "user:alice".into(),
                request_id: Uuid::from_u128(4),
                base_version: 3,
                body: String::new(),
            })
            .unwrap();
        assert_eq!(cleared.version, 4);
        let after_clear = store
            .append_live_journal(JournalAppendRequest {
                project_id: "proj-a".into(),
                state_id: state.id,
                actor: "run:3".into(),
                request_id: Uuid::from_u128(5),
                entry: "fresh start".into(),
            })
            .unwrap();
        assert_eq!(after_clear.version, 5);
        assert_eq!(
            store.read_live_journal("proj-a", state.id).unwrap().body,
            "fresh start"
        );

        // All five versions remain inspectable.
        let history = store
            .list_journal_versions("proj-a", state.id, 0, 10)
            .unwrap();
        assert_eq!(history.len(), 5);
        assert_eq!(history[1].body, "first note\n\nsecond note");
        assert_eq!(history[2].operation, "rewrite");
        assert_eq!(history[2].base_version, Some(2));
        assert_eq!(
            store
                .read_journal_version("proj-a", state.id, 1)
                .unwrap()
                .body,
            "first note"
        );

        // Initial rewrite at base_version 0 rejects blank body and accepts nonblank body.
        assert!(matches!(
            store.rewrite_live_journal(JournalRewriteRequest {
                project_id: "proj-b".into(),
                state_id: state.id,
                actor: "user".into(),
                request_id: Uuid::from_u128(6),
                base_version: 0,
                body: "   ".into(),
            }),
            Err(Error::Invalid(_))
        ));
        let initial_rewrite = store
            .rewrite_live_journal(JournalRewriteRequest {
                project_id: "proj-b".into(),
                state_id: state.id,
                actor: "user".into(),
                request_id: Uuid::from_u128(7),
                base_version: 0,
                body: "seeded by rewrite".into(),
            })
            .unwrap();
        assert_eq!(initial_rewrite.version, 1);
    }

    #[test]
    fn alternate_state_uuid_spellings_target_one_canonical_journal_and_nil_is_rejected() {
        let mut store = test_store();
        let canonical = "33334444-5555-6666-7777-88889999aaaa";
        let upper = canonical.to_ascii_uppercase();
        let simple = "3333444455556666777788889999aaaa";
        let urn = format!("urn:uuid:{canonical}");

        for (idx, spelling) in [canonical, upper.as_str(), simple, urn.as_str()]
            .into_iter()
            .enumerate()
        {
            let state_id = Uuid::parse_str(spelling).unwrap();
            let receipt = store
                .append_live_journal(JournalAppendRequest {
                    project_id: "proj-canon".into(),
                    state_id,
                    actor: "run:1".into(),
                    request_id: Uuid::from_u128((idx + 1) as u128),
                    entry: format!("entry {}", idx + 1),
                })
                .unwrap();
            assert_eq!(receipt.version, (idx + 1) as i64);
        }

        let live = store
            .read_live_journal("proj-canon", Uuid::parse_str(canonical).unwrap())
            .unwrap();
        assert_eq!(live.version, 4);
        assert_eq!(live.body, "entry 1\n\nentry 2\n\nentry 3\n\nentry 4");

        let stored_states: Vec<String> = store
            .db
            .prepare("SELECT DISTINCT state_id FROM journal_versions WHERE project_id='proj-canon'")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(stored_states, vec![canonical.to_owned()]);

        // Nil UUID is rejected at domain boundary.
        assert!(matches!(
            store.append_live_journal(JournalAppendRequest {
                project_id: "proj-canon".into(),
                state_id: Uuid::nil(),
                actor: "run:1".into(),
                request_id: Uuid::from_u128(99),
                entry: "bad".into(),
            }),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            store.read_live_journal("proj-canon", Uuid::nil()),
            Err(Error::Invalid(_))
        ));

        // Raw SQLite CHECK rejects non-canonical state_id or request_id.
        for bad_state in [
            upper.as_str(),
            simple,
            &format!("{{{canonical}}}"),
            "implement",
            &Uuid::nil().to_string(),
        ] {
            store
                .db
                .execute(
                    "INSERT INTO activity(kind, actor) VALUES('journal_updated', 'user')",
                    [],
                )
                .unwrap();
            let seq = store.db.last_insert_rowid();
            let res = store.db.execute(
                "INSERT INTO journals(project_id, state_id, version, activity_sequence, body)
                 VALUES('proj-raw', ?1, 1, ?2, 'body')",
                params![bad_state, seq],
            );
            assert!(res.is_err(), "expected CHECK failure for {bad_state}");
        }
    }

    #[test]
    fn concurrent_first_append_races_produce_ordered_versions_and_writer_bound_retries() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("journals.sqlite");
        {
            let store = Store::open(
                &db_path,
                Keys::new(&"ab".repeat(32), "user", "runner", Some("sk-she-actor")).unwrap(),
                Err("no repository needed".into()),
                String::new(),
                None,
            )
            .unwrap();
            drop(store);
        }

        // Case 1: Two distinct request_ids race to create the first journal entry.
        let mut conn_a = open_file_connection(&db_path);
        let mut conn_b = open_file_connection(&db_path);
        let barrier = Barrier::new(2);
        let (res_a, res_b) = thread::scope(|scope| {
            let left = scope.spawn(|| {
                barrier.wait();
                append_journal(
                    &mut conn_a,
                    JournalAppendRequest {
                        project_id: "proj-race".into(),
                        state_id: STATE_IMPLEMENT,
                        actor: "run:a".into(),
                        request_id: Uuid::from_u128(10),
                        entry: "alpha".into(),
                    },
                )
            });
            let right = scope.spawn(|| {
                barrier.wait();
                append_journal(
                    &mut conn_b,
                    JournalAppendRequest {
                        project_id: "proj-race".into(),
                        state_id: STATE_IMPLEMENT,
                        actor: "run:b".into(),
                        request_id: Uuid::from_u128(11),
                        entry: "beta".into(),
                    },
                )
            });
            (
                left.join().unwrap().unwrap(),
                right.join().unwrap().unwrap(),
            )
        });

        let mut versions = [res_a.version, res_b.version];
        versions.sort();
        assert_eq!(versions, [1, 2]);
        assert_ne!(res_a.activity_sequence, res_b.activity_sequence);

        let v1 = read_journal_version(&conn_a, "proj-race", STATE_IMPLEMENT, 1).unwrap();
        let v2 = read_journal_version(&conn_a, "proj-race", STATE_IMPLEMENT, 2).unwrap();
        let live = read_journal(&conn_a, "proj-race", STATE_IMPLEMENT).unwrap();
        assert_eq!(live.version, 2);
        assert_eq!(
            live.body,
            format!(
                "{}\n\n{}",
                v1.appended_entry.as_deref().unwrap(),
                v2.appended_entry.as_deref().unwrap()
            )
        );

        // Case 2: Same actor + same request_id + same entry race on first append.
        let shared_req = Uuid::from_u128(20);
        let (same_a, same_b) = thread::scope(|scope| {
            let left = scope.spawn(|| {
                barrier.wait();
                append_journal(
                    &mut conn_a,
                    JournalAppendRequest {
                        project_id: "proj-idempotent".into(),
                        state_id: STATE_IMPLEMENT,
                        actor: "run:same".into(),
                        request_id: shared_req,
                        entry: "once".into(),
                    },
                )
            });
            let right = scope.spawn(|| {
                barrier.wait();
                append_journal(
                    &mut conn_b,
                    JournalAppendRequest {
                        project_id: "proj-idempotent".into(),
                        state_id: STATE_IMPLEMENT,
                        actor: "run:same".into(),
                        request_id: shared_req,
                        entry: "once".into(),
                    },
                )
            });
            (
                left.join().unwrap().unwrap(),
                right.join().unwrap().unwrap(),
            )
        });
        assert_eq!(same_a, same_b);
        assert_eq!(same_a.version, 1);
        assert_eq!(
            list_journal_versions(&conn_a, "proj-idempotent", STATE_IMPLEMENT, 0, 10)
                .unwrap()
                .len(),
            1
        );

        // Case 3: Different actors racing with identical request_id and entry on first append.
        let cross_actor_req = Uuid::from_u128(25);
        let (x_a, x_b) = thread::scope(|scope| {
            let left = scope.spawn(|| {
                barrier.wait();
                append_journal(
                    &mut conn_a,
                    JournalAppendRequest {
                        project_id: "proj-cross-actor".into(),
                        state_id: STATE_IMPLEMENT,
                        actor: "run:first".into(),
                        request_id: cross_actor_req,
                        entry: "same text".into(),
                    },
                )
            });
            let right = scope.spawn(|| {
                barrier.wait();
                append_journal(
                    &mut conn_b,
                    JournalAppendRequest {
                        project_id: "proj-cross-actor".into(),
                        state_id: STATE_IMPLEMENT,
                        actor: "run:second".into(),
                        request_id: cross_actor_req,
                        entry: "same text".into(),
                    },
                )
            });
            (left.join().unwrap(), right.join().unwrap())
        });
        assert!(
            x_a.is_ok() ^ x_b.is_ok(),
            "only the original writer may succeed or replay this request_id"
        );
        let err = x_a.err().or_else(|| x_b.err()).unwrap();
        assert!(matches!(err, Error::Conflict(_)));

        // Case 4: Same request_id with conflicting entry races on first append.
        let conflict_req = Uuid::from_u128(30);
        let (c_a, c_b) = thread::scope(|scope| {
            let left = scope.spawn(|| {
                barrier.wait();
                append_journal(
                    &mut conn_a,
                    JournalAppendRequest {
                        project_id: "proj-conflict".into(),
                        state_id: STATE_IMPLEMENT,
                        actor: "run:left".into(),
                        request_id: conflict_req,
                        entry: "left".into(),
                    },
                )
            });
            let right = scope.spawn(|| {
                barrier.wait();
                append_journal(
                    &mut conn_b,
                    JournalAppendRequest {
                        project_id: "proj-conflict".into(),
                        state_id: STATE_IMPLEMENT,
                        actor: "run:right".into(),
                        request_id: conflict_req,
                        entry: "right".into(),
                    },
                )
            });
            (left.join().unwrap(), right.join().unwrap())
        });
        assert!(
            c_a.is_ok() ^ c_b.is_ok(),
            "one must commit and one must conflict"
        );
        let err = c_a.err().or_else(|| c_b.err()).unwrap();
        assert!(matches!(err, Error::Conflict(_)));
        assert_eq!(
            read_journal(&conn_a, "proj-conflict", STATE_IMPLEMENT)
                .unwrap()
                .version,
            1
        );
    }

    #[test]
    fn failed_journal_version_insert_rolls_back_head_and_activity() {
        let mut store = test_store();
        let before: i64 = store
            .db
            .query_row("SELECT count(*) FROM activity", [], |r| r.get(0))
            .unwrap();
        store
            .db
            .execute_batch(
                "CREATE TRIGGER fail_journal_version
                 BEFORE INSERT ON journal_versions
                 BEGIN
                     SELECT RAISE(ABORT, 'fixture rollback');
                 END;",
            )
            .unwrap();
        assert!(
            store
                .append_live_journal(JournalAppendRequest {
                    project_id: "proj-a".into(),
                    state_id: STATE_IMPLEMENT,
                    actor: "user".into(),
                    request_id: Uuid::from_u128(1),
                    entry: "should roll back".into(),
                })
                .is_err()
        );
        let heads: i64 = store
            .db
            .query_row("SELECT count(*) FROM journals", [], |r| r.get(0))
            .unwrap();
        let activities: i64 = store
            .db
            .query_row("SELECT count(*) FROM activity", [], |r| r.get(0))
            .unwrap();
        assert_eq!((heads, activities), (0, before));
    }
}
