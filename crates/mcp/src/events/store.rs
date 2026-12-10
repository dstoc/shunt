use super::{MAX_ATTEMPTS, MAX_SUBSCRIPTIONS, ROTATION_MS};
use crate::api::feed::{ChangeKind, Occurrence};
use anyhow::{Result, bail, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::{
    fs::{self, File, OpenOptions},
    io::ErrorKind,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};
use uuid::Uuid;

const APPLICATION_ID: i64 = 0x534d4350; // SMCP

pub(super) struct Store {
    db: Connection,
    // sqlite's record locks are separate from this process-wide advisory file lock.
    // Hold it until the connection closes so separate adapters never race deliveries.
    _exclusive: File,
    last_feed: String,
}

pub(super) struct Delivery {
    pub subscription: String,
    pub issue: Option<Uuid>,
    pub change: Option<DeliveryChange>,
    pub project: String,
    pub url: String,
    pub current: Vec<u8>,
    pub previous: Option<Vec<u8>>,
    pub previous_until: i64,
    pub expires: i64,
    pub event_id: String,
    pub body: Vec<u8>,
    pub attempts: u32,
}

pub(super) struct DeliveryChange {
    pub after: String,
    pub kind: ChangeKind,
}

impl Store {
    pub fn open(path: &Path, binding: &str, origin: &str) -> Result<Self> {
        const PRIVATE_ERROR: &str = "event state requires a private directory and a private regular file owned by this user";
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let dir = fs::symlink_metadata(parent)?;
        let uid = rustix::process::geteuid().as_raw();
        ensure!(
            dir.is_dir() && dir.uid() == uid && dir.mode() & 0o077 == 0,
            "{PRIVATE_ERROR}"
        );
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
        let file = match options.create_new(true).open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                options.create_new(false).open(path)?
            }
            Err(e) => return Err(e.into()),
        };
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.uid() == uid && meta.nlink() == 1 && meta.mode() & 0o077 == 0,
            "{PRIVATE_ERROR}"
        );
        file.try_lock()
            .map_err(|_| anyhow::anyhow!("event state is already in use"))?;
        let mut db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        let current = fs::symlink_metadata(path)?;
        ensure!(
            meta.dev() == current.dev() && meta.ino() == current.ino(),
            "{PRIVATE_ERROR}"
        );

        let app_id: i64 = db.pragma_query_value(None, "application_id", |r| r.get(0))?;
        if app_id != APPLICATION_ID {
            let count: i64 =
                db.query_row("SELECT COUNT(*) FROM sqlite_schema", [], |r| r.get(0))?;
            ensure!(app_id == 0 && count == 0, "not a Shunt MCP event store");
        }
        db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA secure_delete=ON; PRAGMA synchronous=FULL; PRAGMA trusted_schema=OFF;")?;
        let tx = db.transaction()?;
        if app_id == 0 {
            tx.pragma_update(None, "application_id", APPLICATION_ID)?;
            tx.execute_batch("CREATE TABLE identity (id INTEGER PRIMARY KEY CHECK(id=1), binding TEXT NOT NULL, origin TEXT NOT NULL);
                CREATE TABLE subscription(id TEXT PRIMARY KEY, project TEXT NOT NULL, url TEXT NOT NULL,
                    current_key BLOB NOT NULL, previous_key BLOB, previous_until INTEGER NOT NULL DEFAULT 0,
                    expires INTEGER NOT NULL, verified_at INTEGER NOT NULL);
                CREATE TABLE outbox(subscription TEXT PRIMARY KEY REFERENCES subscription(id) ON DELETE CASCADE,
                    event_id TEXT NOT NULL UNIQUE, body BLOB NOT NULL, due INTEGER NOT NULL,
                    attempts INTEGER NOT NULL DEFAULT 0, status TEXT NOT NULL DEFAULT 'pending');")?;
            tx.execute(
                "INSERT INTO identity VALUES(1,?1,?2)",
                params![binding, origin],
            )?;
        }
        let matches: bool = tx.query_row(
            "SELECT binding=?1 AND origin=?2 FROM identity WHERE id=1",
            params![binding, origin],
            |r| r.get(0),
        )?;
        ensure!(
            matches,
            "event store is bound to a different connection; use a new private state file"
        );
        // Never insert a changed subscription or job into a legacy table.
        // A rolled-back adapter only knows those tables and would otherwise
        // treat an issue change as a routed notification or widen its feed.
        tx.execute_batch("CREATE TABLE IF NOT EXISTS routed_feed(subscription TEXT PRIMARY KEY REFERENCES subscription(id) ON DELETE CASCADE,
            cursor TEXT NOT NULL, generation TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS routed_outbox(event_id TEXT PRIMARY KEY,
            subscription TEXT NOT NULL REFERENCES routed_feed(subscription) ON DELETE CASCADE,
            issue TEXT NOT NULL,body BLOB NOT NULL,due INTEGER NOT NULL,attempts INTEGER NOT NULL DEFAULT 0,
            status TEXT NOT NULL DEFAULT 'pending');
            CREATE INDEX IF NOT EXISTS routed_jobs ON routed_outbox(subscription);
            CREATE TABLE IF NOT EXISTS issue_changed_subscription(
            id TEXT PRIMARY KEY, project TEXT NOT NULL, url TEXT NOT NULL,
            current_key BLOB NOT NULL, previous_key BLOB, previous_until INTEGER NOT NULL DEFAULT 0,
            expires INTEGER NOT NULL, verified_at INTEGER NOT NULL,
            issue TEXT NOT NULL, cursor TEXT NOT NULL, generation TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS issue_changed_outbox(
            event_id TEXT PRIMARY KEY,
            subscription TEXT NOT NULL REFERENCES issue_changed_subscription(id) ON DELETE CASCADE,
            body BLOB NOT NULL, due INTEGER NOT NULL,
            attempts INTEGER NOT NULL DEFAULT 0, status TEXT NOT NULL DEFAULT 'pending',
            after TEXT NOT NULL, kind TEXT NOT NULL CHECK(kind IN ('created','updated')));
            CREATE UNIQUE INDEX IF NOT EXISTS issue_changed_pending ON issue_changed_outbox(subscription)
            WHERE status='pending';")?;
        tx.commit()?;
        Ok(Self {
            db,
            _exclusive: file,
            last_feed: String::new(),
        })
    }

    pub fn cleanup(&self, now: i64) -> Result<()> {
        self.db
            .execute("DELETE FROM subscription WHERE expires<=?1", [now])?;
        self.db.execute("UPDATE subscription SET previous_key=NULL, previous_until=0 WHERE previous_key IS NOT NULL AND previous_until<=?1", [now])?;
        if self.db.execute(
            "UPDATE outbox SET status='attempts_exhausted' WHERE status='pending' AND attempts>=?1 AND due<=?2",
            params![MAX_ATTEMPTS,now],
        )? > 0
        {
            crate::activity(format_args!("event_delivery event=shunt.test outcome=attempts_exhausted"));
        }
        // Routed rows can accumulate indefinitely over the life of a subscription;
        // report exhausted delivery attempts without logging issue, cursor or receiver.
        if self.db.execute(
            "DELETE FROM routed_outbox WHERE status='pending' AND attempts>=?1 AND due<=?2",
            params![MAX_ATTEMPTS, now],
        )? > 0
        {
            crate::activity(format_args!(
                "event_delivery event=issue.routed outcome=attempts_exhausted; reconcile with list_routed_issues"
            ));
        }
        self.db
            .execute("DELETE FROM routed_outbox WHERE status!='pending'", [])?;
        self.db.execute(
            "DELETE FROM issue_changed_subscription WHERE expires<=?1",
            [now],
        )?;
        self.db.execute("UPDATE issue_changed_subscription SET previous_key=NULL,previous_until=0 WHERE previous_key IS NOT NULL AND previous_until<=?1", [now])?;
        if self.db.execute(
            "DELETE FROM issue_changed_outbox WHERE status='pending' AND attempts>=?1 AND due<=?2",
            params![MAX_ATTEMPTS, now],
        )? > 0
        {
            crate::activity(format_args!(
                "event_delivery event=issue.changed outcome=attempts_exhausted"
            ));
        }
        self.db.execute(
            "DELETE FROM issue_changed_outbox WHERE status!='pending'",
            [],
        )?;
        Ok(())
    }
    pub fn remove(&self, id: &str, changed: bool) -> Result<()> {
        let query = if changed {
            "DELETE FROM issue_changed_subscription WHERE id=?1"
        } else {
            "DELETE FROM subscription WHERE id=?1"
        };
        self.db.execute(query, [id])?;
        Ok(())
    }
    // Lack of read-issues invalidates synthetic subscriptions for the project,
    // but it says nothing about authority to receive routed work there.
    pub fn forget_synthetic_project(&self, project: &str) -> Result<()> {
        self.db.execute("DELETE FROM subscription WHERE project=?1 AND NOT EXISTS(SELECT 1 FROM routed_feed f WHERE f.subscription=subscription.id)",[project])?;
        Ok(())
    }
    pub fn available(&self, id: &str) -> Result<bool> {
        available(&self.db, id)
    }
    pub fn cached_verification(&self, url: &str, key: &[u8], now: i64) -> Result<Option<i64>> {
        Ok(self.db.query_row(
            "SELECT max(verified_at) FROM (
            SELECT url,current_key,verified_at,expires FROM subscription
            UNION ALL SELECT url,current_key,verified_at,expires FROM issue_changed_subscription
        ) WHERE url=?1 AND current_key=?2 AND verified_at>?3 AND verified_at<=?4 AND expires>?4",
            params![url, key, now - super::VERIFY_CACHE_MS, now],
            |r| r.get(0),
        )?)
    }

    pub fn activate(&mut self, activation: Activation<'_>, now: i64) -> Result<()> {
        if let Some(issue) = activation.issue {
            return self.activate_changed(activation, issue, now);
        }
        let Activation {
            id,
            project,
            url,
            key,
            expiration,
            verified_at,
            opening_cursor,
            issue: _,
        } = activation;
        let tx = self.db.transaction()?;
        let count = tx.execute(
            "UPDATE subscription SET
            previous_key=CASE WHEN current_key!=?2 THEN current_key ELSE previous_key END,
            previous_until=CASE WHEN current_key!=?2 THEN ?3 ELSE previous_until END,
            current_key=?2, expires=?4, verified_at=?5 WHERE id=?1",
            params![id, key, now + ROTATION_MS, expiration, verified_at],
        )?;
        if count != 0 {
            // A verified refresh retains the replay cursor and pending jobs,
            // but supersedes any source read started before it.
            tx.execute(
                "UPDATE routed_feed SET generation=?2 WHERE subscription=?1",
                params![id, Uuid::new_v4().to_string()],
            )?;
        } else {
            ensure!(available(&tx, id)?, "event subscription capacity reached");
            tx.execute("INSERT INTO subscription(id,project,url,current_key,expires,verified_at) VALUES(?1,?2,?3,?4,?5,?6)",params![id,project,url,key,expiration,verified_at])?;
            if let Some(cursor) = opening_cursor {
                tx.execute(
                    "INSERT INTO routed_feed(subscription,cursor,generation) VALUES(?1,?2,?3)",
                    params![id, cursor, Uuid::new_v4().to_string()],
                )?;
            } else {
                let (event_id, body) =
                    envelope(super::EVENT, serde_json::json!({"project":project}), now)?;
                tx.execute(
                    "INSERT INTO outbox(subscription,event_id,body,due) VALUES(?1,?2,?3,?4)",
                    params![id, event_id, body, now],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn activate_changed(&mut self, a: Activation<'_>, issue: Uuid, now: i64) -> Result<()> {
        let cursor = a
            .opening_cursor
            .ok_or_else(|| anyhow::anyhow!("missing issue change checkpoint"))?;
        let tx = self.db.transaction()?;
        let generation = Uuid::new_v4().to_string();
        let count = tx.execute(
            "UPDATE issue_changed_subscription SET
            previous_key=CASE WHEN current_key!=?2 THEN current_key ELSE previous_key END,
            previous_until=CASE WHEN current_key!=?2 THEN ?3 ELSE previous_until END,
            current_key=?2, expires=?4, verified_at=?5, generation=?6 WHERE id=?1",
            params![
                a.id,
                a.key,
                now + ROTATION_MS,
                a.expiration,
                a.verified_at,
                generation
            ],
        )?;
        if count == 0 {
            ensure!(available(&tx, a.id)?, "event subscription capacity reached");
            tx.execute(
                "INSERT INTO issue_changed_subscription(id,project,url,current_key,expires,verified_at,issue,cursor,generation)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![a.id,a.project,a.url,a.key,a.expiration,a.verified_at,issue.to_string(),cursor,generation],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn next(&self, now: i64) -> Result<Option<Delivery>> {
        Ok(self.db.query_row("SELECT id,project,url,current_key,previous_key,previous_until,expires,event_id,body,attempts,issue,after,kind FROM (
            SELECT s.id,s.project,s.url,s.current_key,s.previous_key,s.previous_until,s.expires,
                o.event_id,o.body,o.attempts,o.due,o.status,o.issue,NULL AS after,NULL AS kind
            FROM (
                SELECT subscription,event_id,body,due,attempts,status,NULL AS issue FROM outbox
                UNION ALL SELECT subscription,event_id,body,due,attempts,status,issue FROM routed_outbox
            ) o JOIN subscription s ON s.id=o.subscription
            UNION ALL
            SELECT s.id,s.project,s.url,s.current_key,s.previous_key,s.previous_until,s.expires,
                o.event_id,o.body,o.attempts,o.due,o.status,s.issue,o.after,o.kind
            FROM issue_changed_outbox o JOIN issue_changed_subscription s ON s.id=o.subscription
        ) WHERE status='pending' AND due<=?1 AND expires>?1 AND attempts<?2 ORDER BY due,id,event_id LIMIT 1",params![now,MAX_ATTEMPTS],
            |r| Ok(Delivery {
                subscription:r.get(0)?,project:r.get(1)?,url:r.get(2)?,current:r.get(3)?,previous:r.get(4)?,previous_until:r.get(5)?,
                expires:r.get(6)?,event_id:r.get(7)?,body:r.get(8)?,attempts:r.get(9)?,
                issue:row_issue(r,10)?,
                change:r.get::<_,Option<String>>(11)?.map(|after| -> rusqlite::Result<_> {
                    let kind = match r.get_ref(12)?.as_str()? {
                        "created" => ChangeKind::Created,
                        "updated" => ChangeKind::Updated,
                        _ => return Err(rusqlite::Error::InvalidQuery),
                    };
                    Ok(DeliveryChange { after, kind })
                }).transpose()?,
            })).optional()?)
    }

    // Charge an attempt *before* network I/O. If the process stops after a
    // receiver accepts but before local acknowledgement, retry the same ID.
    pub fn begin_attempt(&self, job: &Delivery, due: i64) -> Result<()> {
        self.db.execute(
            &format!(
                "UPDATE {} SET attempts=attempts+1,due=?2 WHERE event_id=?1 AND status='pending'",
                job.table()
            ),
            params![job.event_id, due],
        )?;
        Ok(())
    }
    pub fn defer(&self, job: &Delivery, due: i64) -> Result<()> {
        self.db.execute(
            &format!(
                "UPDATE {} SET due=?2 WHERE event_id=?1 AND status='pending'",
                job.table()
            ),
            params![job.event_id, due],
        )?;
        Ok(())
    }
    pub fn settle(&self, job: &Delivery, status: &'static str) -> Result<()> {
        self.db.execute(
            &format!("UPDATE {} SET status=?2 WHERE event_id=?1", job.table()),
            params![job.event_id, status],
        )?;
        Ok(())
    }
    pub fn next_feed(&mut self, now: i64) -> Result<Option<Feed>> {
        let next=self.db.query_row("SELECT id,project,cursor,generation,issue FROM (
            SELECT f.subscription AS id,s.project,f.cursor,f.generation,NULL AS issue FROM routed_feed f
            JOIN subscription s ON s.id=f.subscription
            WHERE s.expires>?1 AND NOT EXISTS (SELECT 1 FROM routed_outbox o WHERE o.subscription=f.subscription AND o.status='pending')
            UNION ALL
            SELECT s.id,s.project,s.cursor,s.generation,s.issue FROM issue_changed_subscription s
            WHERE s.expires>?1 AND NOT EXISTS (SELECT 1 FROM issue_changed_outbox o WHERE o.subscription=s.id AND o.status='pending')
        ) ORDER BY (id<=?2),id LIMIT 1",params![now,self.last_feed],
            |r|Ok(Feed{id:r.get(0)?,project:r.get(1)?,cursor:r.get(2)?,generation:r.get(3)?,issue:row_issue(r,4)?})).optional()?;
        if let Some(f) = &next {
            self.last_feed.clone_from(&f.id);
        }
        Ok(next)
    }
    // Compare both the previous cursor and activation generation. A verified
    // refresh can keep the same cursor but supersedes pre-refresh source reads.
    pub fn accept(
        &mut self,
        f: &Feed,
        cursor: &str,
        events: &[Occurrence],
        now: i64,
    ) -> Result<()> {
        ensure!(
            events.len()
                <= if f.issue.is_some() {
                    1
                } else {
                    crate::api::feed::PAGE_LIMIT
                },
            "oversized issue event frame"
        );
        let tx = self.db.transaction()?;
        let stmt = if f.issue.is_some() {
            "UPDATE issue_changed_subscription SET cursor=?4 WHERE id=?1 AND cursor=?2 AND generation=?3 AND expires>?5"
        } else {
            "UPDATE routed_feed SET cursor=?4 WHERE subscription=?1 AND cursor=?2 AND generation=?3
             AND EXISTS(SELECT 1 FROM subscription WHERE id=?1 AND expires>?5)"
        };
        if tx.execute(stmt, params![f.id, f.cursor, f.generation, cursor, now])? == 1 {
            for occurrence in events {
                match occurrence {
                    Occurrence::Routed(issue) if f.issue.is_none() => {
                        let (id, body) = envelope(
                            super::ROUTED,
                            serde_json::json!({"project":f.project,"issue":issue}),
                            now,
                        )?;
                        tx.execute("INSERT INTO routed_outbox(subscription,issue,event_id,body,due) VALUES(?1,?2,?3,?4,?5)",params![f.id,issue.to_string(),id,body,now])?;
                    }
                    Occurrence::Changed { issue, kind } if f.issue == Some(*issue) => {
                        let (id, body) = envelope(
                            super::CHANGED,
                            serde_json::json!({"project":f.project,"issue":issue,"kind":kind}),
                            now,
                        )?;
                        tx.execute("INSERT INTO issue_changed_outbox(subscription,event_id,body,due,after,kind) VALUES(?1,?2,?3,?4,?5,?6)",params![f.id,id,body,now,f.cursor,kind.label()])?;
                    }
                    _ => bail!("unexpected issue event occurrence"),
                }
            }
        }
        tx.commit()?;
        Ok(())
    }
    pub fn forget_feed(&self, f: &Feed) -> Result<()> {
        let stmt = if f.issue.is_some() {
            "DELETE FROM issue_changed_subscription WHERE id=?1 AND cursor=?2 AND generation=?3"
        } else {
            "DELETE FROM subscription WHERE id=?1 AND EXISTS
             (SELECT 1 FROM routed_feed WHERE subscription=?1 AND cursor=?2 AND generation=?3)"
        };
        self.db
            .execute(stmt, params![f.id, f.cursor, f.generation])?;
        Ok(())
    }
    #[cfg(test)]
    pub fn outcome(&self, id: &str) -> (String, u32) {
        self.db
            .query_row(
                "SELECT status,attempts FROM outbox WHERE subscription=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    }
}

#[derive(Clone, Copy)]
pub(super) struct Activation<'a> {
    pub id: &'a str,
    pub project: &'a str,
    pub url: &'a str,
    pub key: &'a [u8],
    pub expiration: i64,
    pub verified_at: i64,
    pub opening_cursor: Option<&'a str>,
    pub issue: Option<Uuid>,
}

impl Delivery {
    fn table(&self) -> &'static str {
        if self.change.is_some() {
            "issue_changed_outbox"
        } else if self.issue.is_some() {
            "routed_outbox"
        } else {
            "outbox"
        }
    }
}
pub(super) struct Feed {
    pub id: String,
    pub project: String,
    pub cursor: String,
    generation: String,
    pub issue: Option<Uuid>,
}

fn available(db: &Connection, id: &str) -> Result<bool> {
    Ok(db.query_row(
        "WITH all_subscriptions AS (
        SELECT id FROM subscription UNION ALL SELECT id FROM issue_changed_subscription
    ) SELECT EXISTS(SELECT 1 FROM all_subscriptions WHERE id=?1) OR
        (SELECT count(*) FROM all_subscriptions) < ?2",
        params![id, MAX_SUBSCRIPTIONS],
        |r| r.get(0),
    )?)
}

fn row_issue(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<Option<Uuid>> {
    row.get::<_, Option<String>>(column)?
        .map(|s| {
            Uuid::parse_str(&s).map_err(|err| {
                rusqlite::Error::FromSqlConversionFailure(
                    column,
                    rusqlite::types::Type::Text,
                    Box::new(err),
                )
            })
        })
        .transpose()
}

fn envelope(name: &str, data: serde_json::Value, now: i64) -> Result<(String, Vec<u8>)> {
    let event_id = format!("evt_{}", Uuid::new_v4());
    let body = serde_json::to_vec(
        &serde_json::json!({"eventId":event_id,"timestamp":super::iso8601(now)?,"name":name,"data":data,"cursor":null}),
    )?;
    Ok((event_id, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Match the event-store reads in the last adapter without issue.changed.
    const LEGACY_FEED: &str = "SELECT f.subscription,s.project,f.cursor,f.generation FROM routed_feed f JOIN subscription s ON s.id=f.subscription
            WHERE s.expires>?1 AND NOT EXISTS (SELECT 1 FROM routed_outbox o WHERE o.subscription=f.subscription AND o.status='pending')
            ORDER BY (f.subscription<=?2),f.subscription LIMIT 1";
    const LEGACY_JOB: &str = "SELECT s.id,s.project,s.url,s.current_key,s.previous_key,s.previous_until,s.expires,o.event_id,o.body,o.attempts,o.issue FROM (
            SELECT subscription,event_id,body,due,attempts,status,NULL AS issue FROM outbox
            UNION ALL SELECT subscription,event_id,body,due,attempts,status,issue FROM routed_outbox
            ) o JOIN subscription s ON s.id=o.subscription
            WHERE o.status='pending' AND o.due<=?1 AND s.expires>?1 AND o.attempts<?2 ORDER BY o.due,s.id,o.event_id LIMIT 1";

    #[test]
    fn rollback_reader_cannot_discover_or_deliver_changed_state() -> Result<()> {
        let root = tempfile::tempdir()?;
        fs::set_permissions(
            root.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )?;
        let path = root.path().join("events.db");
        let origin = "https://receiver.example";
        let now = 1_800_000_000_000;
        let mut store = Store::open(&path, "fixture", origin)?;
        let issue = Uuid::new_v4();
        let changed = Activation {
            id: "a-changed",
            project: "ops",
            url: origin,
            key: &[1; 32],
            expiration: now + 60_000,
            verified_at: now,
            opening_cursor: Some("changed-start"),
            issue: Some(issue),
        };
        store.activate(changed, now)?;
        let routed = Activation {
            id: "b-routed",
            opening_cursor: Some("routed-start"),
            issue: None,
            ..changed
        };
        store.activate(routed, now)?;
        store.activate(
            Activation {
                id: "c-test",
                opening_cursor: None,
                ..routed
            },
            now,
        )?;

        // The changed ID sorts first, so a shared table would make the old
        // scheduler select it before the valid routed feed and deliver it as routed.
        let old_feed: String = store
            .db
            .query_row(LEGACY_FEED, params![now, ""], |r| r.get(0))?;
        assert_eq!(old_feed, "b-routed");
        let stale = store.next_feed(now)?.unwrap();
        assert_eq!(stale.id, "a-changed");
        assert_eq!(stale.issue, Some(issue));
        store.activate(
            Activation {
                opening_cursor: Some("must-not-replace-checkpoint"),
                ..changed
            },
            now,
        )?;
        store.forget_feed(&stale)?;
        let route = store.next_feed(now)?.unwrap();
        assert_eq!(route.id, "b-routed");
        assert!(route.issue.is_none());
        let change = store.next_feed(now)?.unwrap();
        assert_eq!(
            (change.id.as_str(), change.cursor.as_str()),
            ("a-changed", "changed-start")
        );
        store.accept(&route, "routed-end", &[Occurrence::Routed(issue)], now)?;
        store.accept(
            &change,
            "changed-end",
            &[Occurrence::Changed {
                issue,
                kind: ChangeKind::Updated,
            }],
            now,
        )?;
        drop(store);

        // Reopen durable state. A simulated rollback still sees only the old
        // job; the current adapter must route change and queue jobs differently.
        let store = Store::open(&path, "fixture", origin)?;
        let old_job: String = store
            .db
            .query_row(LEGACY_JOB, params![now, MAX_ATTEMPTS], |r| r.get(0))?;
        assert_eq!(old_job, "b-routed");
        assert_eq!(
            store
                .db
                .query_row("SELECT count(*) FROM subscription", [], |r| r
                    .get::<_, i64>(0))?,
            2,
            "even the legacy subscription table must not contain changed state"
        );

        let job = store.next(now)?.unwrap();
        assert_eq!(
            (job.subscription.as_str(), job.issue),
            ("a-changed", Some(issue))
        );
        let change = job.change.as_ref().unwrap();
        assert_eq!(
            (change.after.as_str(), change.kind),
            ("changed-start", ChangeKind::Updated)
        );
        store.settle(&job, "received")?;
        let job = store.next(now)?.unwrap();
        assert_eq!(
            (job.subscription.as_str(), job.issue),
            ("b-routed", Some(issue))
        );
        assert!(job.change.is_none());
        store.settle(&job, "received")?;
        let job = store.next(now)?.unwrap();
        assert_eq!((job.subscription.as_str(), job.issue), ("c-test", None));
        assert!(job.change.is_none());
        Ok(())
    }
}
