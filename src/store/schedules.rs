use super::*;
use crate::schedule::{Action, Control, Definition, TriggerReceipt};

pub(crate) fn require_control(db: &Connection) -> rusqlite::Result<()> {
    db.query_row(
        "SELECT 1 FROM schedule_control WHERE singleton=1",
        [],
        |_| Ok(()),
    )
}

pub(crate) fn utc_minute() -> Result<i64> {
    use std::time::{SystemTime, UNIX_EPOCH};
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::Invalid("wall clock is outside scheduling range"))?;
    Ok((elapsed.as_secs() / 60) as i64)
}

pub struct Work {
    pub revision: i64,
    pub high: i64,
    pub expression: String,
    pub timezone: String,
    pub now: i64,
}

fn receipt(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "utc_minute": row.get::<_, i64>(0)?,
        "disposition": row.get::<_, String>(1)?,
        "issue_id": row.get::<_, Option<String>>(2)?,
    }))
}

impl Store {
    pub fn schedule_user(&self, key: &str) -> Result<()> {
        self.keys.user(key).then_some(()).ok_or(Error::Unauthorized)
    }

    pub fn schedule_status(&self, key: &str) -> Result<Value> {
        self.schedule_user(key)?;
        let (revision, paused): (i64, bool) =
            self.db
                .query_row("SELECT revision,paused FROM schedule_control", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?;
        let schedule = self
            .db
            .query_row(
                "SELECT expression, timezone, task, enabled, considered_through, next_due,
                    searched_through, workflow_revision, initial_state FROM schedule",
                [],
                |r| {
                    Ok(json!({
                        "expression": r.get::<_, String>(0)?,
                        "timezone": r.get::<_, String>(1)?,
                        "task": r.get::<_, String>(2)?,
                        "workflow_state": r.get::<_,String>(8)?,
                        "workflow_revision": r.get::<_,u32>(7)?,
                        "enabled": r.get::<_, bool>(3)?,
                        "considered_through": r.get::<_, i64>(4)?,
                        "next_due": r.get::<_, Option<i64>>(5)?,
                        "searched_through": r.get::<_, Option<i64>>(6)?,
                    }))
                },
            )
            .optional()?;
        let latest = self
            .db
            .query_row(
                "SELECT utc_minute,disposition,issue_id FROM schedule_receipts
             ORDER BY utc_minute DESC LIMIT 1",
                [],
                receipt,
            )
            .optional()?;
        Ok(json!({
            "revision": revision, "paused": paused, "restore_held":restore::identity(&self.db)?.is_some(), "schedule": schedule,
            "latest_receipt": latest,
        }))
    }

    pub fn timer_receipt(&self, key: &str, minute: i64) -> Result<Value> {
        self.schedule_user(key)?;
        self.db
            .query_row(
                "SELECT utc_minute,disposition,issue_id FROM schedule_receipts WHERE utc_minute=?",
                [minute],
                receipt,
            )
            .optional()?
            .ok_or(Error::MissingReceipt)
    }

    pub fn install_schedule(&mut self, key: &str, d: Definition, now: i64) -> Result<Value> {
        self.schedule_user(key)?;
        blockers::validate_task(&d.task)?;
        let revision = d.workflow_revision.unwrap_or(WORKFLOW_REVISION);
        let tx = self.db.transaction()?;
        let initial = blockers::initial_state(&tx, revision)?;
        let inserted = tx.execute(
            "INSERT INTO schedule(singleton,expression,timezone,task,enabled,considered_through,workflow_revision,initial_state)
             VALUES(1,?,?,?,1,?,?,?) ON CONFLICT(singleton) DO NOTHING",
            params![d.expression, d.timezone, d.task, now, revision, initial],
        )?;
        if inserted != 0 {
            tx.execute("UPDATE schedule_control SET revision=revision+1", [])?;
        } else if !tx.query_row(
            "SELECT expression=? AND timezone=? AND task=? AND workflow_revision=? FROM schedule",
            params![d.expression, d.timezone, d.task, revision],
            |r| r.get::<_, bool>(0),
        )? {
            return Err(Error::Conflict("the tracer schedule is already configured"));
        }
        tx.commit()?;
        self.schedule_status(key)
    }

    pub fn schedule_control(&mut self, key: &str, op: Control, now: i64) -> Result<Value> {
        self.schedule_user(key)?;
        let tx = self.db.transaction()?;
        let revision: i64 =
            tx.query_row("SELECT revision FROM schedule_control", [], |r| r.get(0))?;
        if revision != op.base_revision {
            return Err(Error::Conflict("stale schedule control revision"));
        }
        let changed = match op.action {
            Action::Pause | Action::Resume => {
                let paused = matches!(op.action, Action::Pause);
                tx.execute(
                    "UPDATE schedule_control SET paused=?1 WHERE paused!=?1",
                    [paused],
                )?
            }
            Action::Enable | Action::Disable => {
                let enabled = matches!(op.action, Action::Enable);
                let current: bool = tx
                    .query_row("SELECT enabled FROM schedule", [], |r| r.get(0))
                    .optional()?
                    .ok_or(Error::Conflict("configure the tracer schedule first"))?;
                if current == enabled {
                    0
                } else {
                    tx.execute("UPDATE schedule SET enabled=?", [enabled])?
                }
            }
        };
        if changed != 0 {
            tx.execute("UPDATE schedule_control SET revision=revision+1", [])?;
            anchor(&tx, now)?;
        }
        tx.commit()?;
        self.schedule_status(key)
    }

    pub fn trigger_schedule(
        &mut self,
        key: &str,
        request_id: Uuid,
    ) -> Result<(TriggerReceipt, bool)> {
        self.schedule_user(key)?;
        let tx = self.db.transaction()?;
        let accepted: Option<String> = tx
            .query_row(
                "SELECT i.id FROM manual_schedule_receipts m JOIN issues i ON i.number=m.issue_number
                 WHERE m.request_id=?",
                [request_id.to_string()], |r| r.get(0),
            ).optional()?;
        if let Some(id) = accepted {
            return Ok((
                TriggerReceipt {
                    request_id,
                    issue_id: parse_id(&id)?,
                },
                false,
            ));
        }
        restore::allow_work(&tx)?;
        let eligible: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM schedule,schedule_control WHERE enabled AND NOT paused)",
            [],
            |r| r.get(0),
        )?;
        if !eligible {
            return Err(Error::Conflict(
                "manual trigger requires an enabled, unpaused schedule",
            ));
        }
        let issue_id = create_occurrence(&tx, "user")?.ok_or(Error::Conflict(
            "a previous occurrence is still open or settling",
        ))?;
        tx.execute(
            "INSERT INTO manual_schedule_receipts(issue_number,request_id)
             SELECT number,? FROM issues WHERE id=?",
            params![request_id.to_string(), issue_id.to_string()],
        )?;
        tx.commit()?;
        Ok((
            TriggerReceipt {
                request_id,
                issue_id,
            },
            true,
        ))
    }

    pub fn timer_work(&self, now: i64) -> Result<Option<Work>> {
        if restore::identity(&self.db)?.is_some() {
            return Ok(None);
        }
        Ok(self.db.query_row(
            "SELECT revision,considered_through,expression,timezone FROM schedule,schedule_control
             WHERE enabled AND NOT paused AND (searched_through IS NULL OR searched_through < ?)",
            [now], |r| Ok(Work {
                revision: r.get(0)?, high: r.get(1)?, expression: r.get(2)?,
                timezone: r.get(3)?, now,
            }),
        ).optional()?)
    }

    pub fn commit_timer(
        &mut self,
        work: Work,
        now: i64,
        consider: bool,
        next: Option<i64>,
        searched: i64,
    ) -> Result<bool> {
        if now != work.now {
            return Ok(false);
        }
        let tx = self.db.transaction()?;
        if restore::identity(&tx)?.is_some() {
            return Ok(false);
        }
        let updated = tx.execute(
            "UPDATE schedule SET considered_through=max(considered_through,?),
            next_due=?, searched_through=?
            WHERE enabled AND considered_through=? AND (searched_through IS NULL OR searched_through<?)
            AND EXISTS (SELECT 1 FROM schedule_control WHERE NOT paused AND revision=?)",
            params![now, next, searched, work.high, now, work.revision],
        )?;
        if updated == 0 {
            return Ok(false);
        }
        let mut created = false;
        if consider && now > work.high {
            let issue = create_occurrence(&tx, "schedule:tracer")?.map(|id| id.to_string());
            created = issue.is_some();
            let disposition = if created {
                "created"
            } else {
                "skipped_overlap"
            };
            tx.execute(
                "INSERT INTO schedule_receipts VALUES(?,?,?)",
                params![now, disposition, issue],
            )?;
        }
        tx.commit()?;
        Ok(created)
    }
}
// Each creation can proceed only after both sources' latest creations settle.
// The tracer cannot reopen a terminal issue. Select the last manual issue by
// allocation order so repeated or backward wall time cannot change ownership.
fn create_occurrence(tx: &Transaction, actor: &str) -> Result<Option<Uuid>> {
    let overlap: bool = tx.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM issues i
            WHERE (i.id=(
                SELECT issue_id FROM schedule_receipts WHERE issue_id IS NOT NULL
                ORDER BY utc_minute DESC LIMIT 1
            ) OR i.number=(SELECT max(issue_number) FROM manual_schedule_receipts))
            AND (NOT EXISTS(
                SELECT 1 FROM workflow_states s
                WHERE (s.revision,s.id)=(i.workflow_revision,i.workflow_state) AND s.kind='terminal'
            ) OR EXISTS(
                SELECT 1 FROM runs r WHERE r.issue_id=i.id
                AND ((r.finish IS NULL AND r.recovery IS NULL) OR r.stop_pending)
            ))
        )",
        [],
        |r| r.get(0),
    )?;
    if overlap {
        return Ok(None);
    }
    let (task, revision): (String, u32) =
        tx.query_row("SELECT task,workflow_revision FROM schedule", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
    let id = blockers::insert_entered_issue(tx, Uuid::new_v4(), &task, revision, "[[],[]]", None)?;
    event(tx, "issue_created", actor, &id.to_string(), None)?;
    Ok(Some(id))
}

pub(super) fn anchor(db: &Connection, now: i64) -> Result<()> {
    db.execute(
        "UPDATE schedule SET considered_through=max(considered_through,?),
                next_due=NULL,searched_through=NULL",
        [now],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn definition() -> Definition {
        Definition {
            expression: "* * * * *".into(),
            timezone: "UTC".into(),
            task: "no-op".into(),
            workflow_revision: Some(13),
        }
    }
    fn fixture_store(path: &Path) -> Store {
        let keys = Keys::new(&"ab".repeat(32), "test-user", "test-runner", None).unwrap();
        let workflow: shunt::workflow::Definition = serde_json::from_value(json!({
            "revision":13,"initial_external_wait":"intake",
            "activate":{"actor":"external:tracer","to_work":"build"},
            "complete":{"to_terminal":"shipped"}
        }))
        .unwrap();
        Store::open(
            path,
            keys,
            Err("fixture".into()),
            String::new(),
            Some(&workflow),
        )
        .unwrap()
    }

    #[test]
    fn restore_blocks_inflight_timer_and_new_manual_work_and_reanchors_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = fixture_store(&dir.path().join("db"));
        let user = "test-user";
        let high = utc_minute().unwrap() - 40;
        db.install_schedule(user, definition(), high).unwrap();
        let work = db.timer_work(high + 1).unwrap().unwrap();
        let restore_id = Uuid::new_v4();
        db.db
            .execute(
                "UPDATE restore_control SET restore_id=?",
                [restore_id.to_string()],
            )
            .unwrap();
        let before = db.schedule_status(user).unwrap();
        assert!(db.timer_work(high + 1).unwrap().is_none());
        assert!(
            !db.commit_timer(work, high + 1, true, Some(high + 2), high + 1)
                .unwrap()
        );
        let request = Uuid::new_v4();
        assert!(matches!(
            db.trigger_schedule(user, request),
            Err(Error::Conflict("dispatch held after restore"))
        ));
        assert_eq!(before, db.schedule_status(user).unwrap());
        db.db.execute_batch("CREATE TEMP TRIGGER deny_anchor BEFORE UPDATE ON schedule BEGIN SELECT RAISE(ABORT,'fixture'); END;").unwrap();
        assert!(matches!(
            db.activate_restored(user, restore_id, true),
            Err(Error::Database(_))
        ));
        assert_eq!(before, db.schedule_status(user).unwrap());
        db.db.execute_batch("DROP TRIGGER deny_anchor").unwrap();
        let lower = utc_minute().unwrap();
        db.activate_restored(user, restore_id, true).unwrap();
        let after = db.schedule_status(user).unwrap();
        assert_eq!(after["restore_held"], false);
        let anchor = after["schedule"]["considered_through"].as_i64().unwrap();
        assert!((lower..=utc_minute().unwrap()).contains(&anchor));
        assert!(db.timer_receipt(user, high + 1).is_err());
        assert!(db.trigger_schedule(user, request).unwrap().1);
    }

    #[test]
    fn restore_activation_preserves_explicit_operator_pause_or_disable() {
        for action in [Action::Pause, Action::Disable] {
            let dir = tempfile::tempdir().unwrap();
            let mut db = fixture_store(&dir.path().join("db"));
            let user = "test-user";
            let now = utc_minute().unwrap();
            db.install_schedule(user, definition(), now - 10).unwrap();
            let prior = db
                .schedule_control(
                    user,
                    Control {
                        action,
                        base_revision: 1,
                    },
                    now - 5,
                )
                .unwrap();
            let id = Uuid::new_v4();
            db.db
                .execute("UPDATE restore_control SET restore_id=?", [id.to_string()])
                .unwrap();
            db.activate_restored(user, id, true).unwrap();
            let current = db.schedule_status(user).unwrap();
            assert_eq!(current["paused"], prior["paused"]);
            assert_eq!(current["schedule"]["enabled"], prior["schedule"]["enabled"]);
            assert_eq!(current["revision"], prior["revision"]);
            assert!(db.timer_work(now + 1).unwrap().is_none());
            assert!(matches!(
                db.trigger_schedule(user, Uuid::new_v4()),
                Err(Error::Conflict(_))
            ));
        }
    }

    #[test]
    fn manual_and_cron_serialize_and_receipt_failure_rolls_back() {
        let user = "test-user";
        for manual_first in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let mut db = fixture_store(&dir.path().join("db"));
            db.install_schedule(user, definition(), 100).unwrap();
            // In both orders the timer read the same due minute before either write.
            let due = db.timer_work(101).unwrap().unwrap();
            let id = Uuid::new_v4();
            let before = db.schedule_status(user).unwrap();
            db.db
                .execute_batch(
                    "CREATE TEMP TRIGGER fail_manual BEFORE INSERT ON manual_schedule_receipts
                BEGIN SELECT RAISE(ABORT,'fixture'); END;",
                )
                .unwrap();
            assert!(matches!(
                db.trigger_schedule(user, id),
                Err(Error::Database(_))
            ));
            assert_eq!(db.schedule_status(user).unwrap(), before);
            for table in [
                "issues",
                "activity",
                "schedule_receipts",
                "manual_schedule_receipts",
            ] {
                let count: i64 = db
                    .db
                    .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                    .unwrap();
                assert_eq!(count, 0);
            }
            db.db.execute_batch("DROP TRIGGER fail_manual").unwrap();
            if manual_first {
                let (first, created) = db.trigger_schedule(user, id).unwrap();
                assert!(created);
                assert_eq!(db.schedule_status(user).unwrap(), before);
                assert!(!db.commit_timer(due, 101, true, Some(102), 101).unwrap());
                assert_eq!(
                    db.timer_receipt(user, 101).unwrap()["disposition"],
                    "skipped_overlap"
                );
                assert_eq!(db.trigger_schedule(user, id).unwrap(), (first, false));
            } else {
                assert!(db.commit_timer(due, 101, true, Some(102), 101).unwrap());
                let after = db.schedule_status(user).unwrap();
                assert!(matches!(
                    db.trigger_schedule(user, id),
                    Err(Error::Conflict(_))
                ));
                assert_eq!(db.schedule_status(user).unwrap(), after);
            }
            let (issues, entries, cron, manual):(i64,i64,i64,i64)=db.db.query_row(
                "SELECT (SELECT count(*) FROM issues WHERE workflow_revision=13 AND workflow_state='intake' AND state_entry_version=1),
                        (SELECT count(*) FROM activity WHERE kind='issue_created'),
                        (SELECT count(*) FROM schedule_receipts WHERE utc_minute=101),
                        (SELECT count(*) FROM manual_schedule_receipts)",
                [],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap();
            assert_eq!(
                (issues, entries, cron, manual),
                (1, 1, 1, i64::from(manual_first))
            );
        }
    }

    #[test]
    fn stale_work_duplicate_tick_and_failed_receipt_leave_no_partial_creation() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = fixture_store(&dir.path().join("db"));
        let user = "test-user";
        let unknown = Definition {
            workflow_revision: Some(14),
            ..definition()
        };
        assert!(matches!(
            db.install_schedule(user, unknown, 100),
            Err(Error::Invalid(_))
        ));
        assert_eq!(db.schedule_status(user).unwrap()["revision"], 0);
        assert!(db.schedule_status(user).unwrap()["schedule"].is_null());
        db.install_schedule(user, definition(), 100).unwrap();
        let stale = db.timer_work(101).unwrap().unwrap();
        db.schedule_control(
            user,
            Control {
                action: Action::Pause,
                base_revision: 1,
            },
            101,
        )
        .unwrap();
        db.schedule_control(
            user,
            Control {
                action: Action::Resume,
                base_revision: 2,
            },
            101,
        )
        .unwrap();
        assert!(!db.commit_timer(stale, 101, true, Some(102), 101).unwrap());
        assert!(db.timer_receipt(user, 101).is_err());

        let tick = |db: &mut Store| {
            let work = db.timer_work(102).unwrap().unwrap();
            db.commit_timer(work, 102, true, Some(103), 102)
        };
        let duplicate = db.timer_work(102).unwrap().unwrap();
        db.db
            .execute_batch(
                "CREATE TEMP TRIGGER inject BEFORE INSERT ON schedule_receipts
            BEGIN SELECT RAISE(ABORT,'fixture'); END;",
            )
            .unwrap();
        assert!(tick(&mut db).is_err());
        for table in ["issues", "activity", "schedule_receipts"] {
            assert_eq!(
                db.db
                    .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                        .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }
        assert_eq!(
            db.schedule_status(user).unwrap()["schedule"]["considered_through"],
            101
        );
        db.db.execute_batch("DROP TRIGGER inject").unwrap();
        assert!(tick(&mut db).unwrap());
        assert!(
            !db.commit_timer(duplicate, 102, true, Some(103), 102)
                .unwrap()
        );
        let first = db.timer_receipt(user, 102).unwrap();
        assert_eq!(first["disposition"], "created");
        let issue = first["issue_id"].as_str().unwrap();
        let projected:(String,String,i64) = db.db.query_row(
            "SELECT actor,workflow_state,issue_version FROM activity WHERE issue_id=? AND kind='issue_created'",
            [issue],|r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))
        ).unwrap();
        assert_eq!(projected, ("schedule:tracer".into(), "intake".into(), 1));
        let pinned = db.show(user, parse_id(issue).unwrap()).unwrap();
        assert_eq!(pinned["workflow_revision"], 13);
        assert_eq!(pinned["state_entry_version"], 1);
        let work = db.timer_work(103).unwrap().unwrap();
        assert!(!db.commit_timer(work, 103, true, Some(104), 103).unwrap());
        assert_eq!(
            db.timer_receipt(user, 103).unwrap()["disposition"],
            "skipped_overlap"
        );
        assert_eq!(db.timer_receipt(user, 102).unwrap(), first);
        assert!(db.timer_work(99).unwrap().is_none());
    }
}
