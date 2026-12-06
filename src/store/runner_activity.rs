//! Durable, separately ordered activity for each runner owner.
use super::*;
use ring::hmac;

pub(crate) const PATH: &str = "/v1/runners/activity";
const PAGE: usize = 100;
const INVALID_CURSOR: Error =
    Error::Invalid("invalid runner activity cursor; omit --after to start again");

#[derive(Clone, Copy, Debug, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    Connected,
    Disconnected,
    PickupPaused,
    PickupResumed,
    CapabilitiesChanged,
}

impl Kind {
    pub(crate) fn text(self) -> &'static str {
        match self {
            Self::Connected => "connected",
            Self::Disconnected => "disconnected",
            Self::PickupPaused => "pickup_paused",
            Self::PickupResumed => "pickup_resumed",
            Self::CapabilitiesChanged => "capabilities_changed",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        Ok(match value {
            "connected" => Self::Connected,
            "disconnected" => Self::Disconnected,
            "pickup_paused" => Self::PickupPaused,
            "pickup_resumed" => Self::PickupResumed,
            "capabilities_changed" => Self::CapabilitiesChanged,
            _ => return Err(Error::Invalid("invalid runner activity kind")),
        })
    }
}

#[derive(serde::Serialize, ts_rs::TS)]
pub(crate) struct Event {
    #[ts(type = "number")]
    sequence: i64,
    #[ts(type = "number")]
    timestamp: i64,
    runner_id: Uuid,
    kind: Kind,
}

#[derive(serde::Serialize, ts_rs::TS)]
pub(crate) struct Page {
    events: Vec<Event>,
    next_cursor: String,
    more: bool,
}

pub(super) fn record(tx: &Transaction<'_>, runner: Uuid, timestamp: i64, kind: Kind) -> Result<()> {
    let count = tx.execute(
        "INSERT INTO runner_activity(user_id,sequence,timestamp,runner_id,kind)
         SELECT owner,coalesce((SELECT max(a.sequence) FROM runner_activity a
                                WHERE a.user_id=r.owner),0)+1,
                max(?2,coalesce((SELECT a.timestamp FROM runner_activity a WHERE a.user_id=r.owner
                                 ORDER BY a.sequence DESC LIMIT 1),0)),
                id,?3
         FROM runners r WHERE id=?1",
        params![runner.to_string(), timestamp, kind.text()],
    )?;
    if count != 1 {
        return Err(Error::Missing);
    }
    Ok(())
}

fn connected(db: &Connection, runner: Uuid) -> Result<bool> {
    Ok(db
        .query_row(
            "SELECT kind='connected' FROM runner_activity
             WHERE runner_id=? AND kind IN ('connected','disconnected')
             ORDER BY sequence DESC LIMIT 1",
            [runner.to_string()],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(false))
}

pub(super) fn disconnect(tx: &Transaction<'_>, runner: Uuid, now: i64) -> Result<()> {
    if connected(tx, runner)? {
        record(tx, runner, now, Kind::Disconnected)?;
    }
    Ok(())
}

// A process restart or restored copy has no active wire connections. Reconcile
// the durable owner log before any new generation can be admitted.
pub(super) fn restart(tx: &Transaction<'_>, now: i64) -> Result<()> {
    let mut active = tx.prepare(
        "SELECT r.id FROM runners r WHERE
         (SELECT kind FROM runner_activity
          WHERE runner_id=r.id AND kind IN ('connected','disconnected')
          ORDER BY sequence DESC LIMIT 1)='connected'
         ORDER BY r.owner,r.id",
    )?;
    let ids = active
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for runner in ids {
        record(tx, parse_id(&runner)?, now, Kind::Disconnected)?;
    }
    Ok(())
}

fn epoch(db: &Connection) -> Result<String> {
    Ok(db.query_row(
        "SELECT runner_activity_epoch FROM restore_control WHERE singleton=1",
        [],
        |row| row.get(0),
    )?)
}

fn cursor_input(sequence: i64, epoch: &str, user: &str) -> Vec<u8> {
    [
        &sequence.to_be_bytes()[..],
        epoch.as_bytes(),
        user.as_bytes(),
    ]
    .concat()
}

fn seal(key: &hmac::Key, epoch: &str, user: &str, sequence: i64) -> String {
    let tag = hmac::sign(key, &cursor_input(sequence, epoch, user));
    format!("{sequence:016x}{}", hex::encode(tag.as_ref()))
}

fn open(key: &hmac::Key, epoch: &str, user: &str, cursor: &str) -> Result<i64> {
    if cursor.len() != 80
        || !cursor
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(INVALID_CURSOR);
    }
    let (sequence, tag) = cursor.split_at(16);
    let sequence = i64::from_str_radix(sequence, 16).map_err(|_| INVALID_CURSOR)?;
    let mut decoded = [0; 32];
    hex::decode_to_slice(tag, &mut decoded).map_err(|_| INVALID_CURSOR)?;
    hmac::verify(key, &cursor_input(sequence, epoch, user), &decoded)
        .map_err(|_| INVALID_CURSOR)?;
    Ok(sequence)
}

impl Store {
    pub(super) fn retry_runner_disconnects(&mut self) -> Result<()> {
        if self.pending_runner_disconnects.is_empty() {
            return Ok(());
        }
        let tx = self.db.transaction()?;
        let batch: Vec<_> = self
            .pending_runner_disconnects
            .iter()
            .take(32)
            .map(|(&runner, &(generation, closed_at))| (runner, generation, closed_at))
            .collect();
        for &(runner, _, closed_at) in &batch {
            // A successful declaration flushes its old disconnect before
            // publishing the new generation. Never close any live stream here.
            if !self.connections.contains_key(&runner) {
                disconnect(&tx, runner, closed_at)?;
            }
        }
        tx.commit()?;
        for (runner, generation, _) in batch {
            if self
                .pending_runner_disconnects
                .get(&runner)
                .is_some_and(|&(current, _)| current == generation)
            {
                self.pending_runner_disconnects.remove(&runner);
            }
        }
        Ok(())
    }

    pub(crate) fn runner_activity(&self, bearer: &str, after: Option<&str>) -> Result<Page> {
        let principal = execution_access::direct_principal(&self.db, &self.keys, bearer)?;
        let user = principal.id();
        let epoch = epoch(&self.db)?;
        page(&self.db, &self.keys, &epoch, user, after, LOCAL_PAGE)
    }
}

const LOCAL_PAGE: &str = "SELECT sequence,timestamp,runner_id,kind FROM runner_activity
                         WHERE user_id=?1 AND sequence>?2 ORDER BY sequence LIMIT ?3";
pub(crate) const DEPLOYMENT_PAGE: &str =
    "SELECT sequence,timestamp,runner_id,kind FROM deployment_runner_activity
     WHERE user_id=?1 AND sequence>?2 ORDER BY sequence LIMIT ?3";

pub(crate) fn page(
    db: &Connection,
    keys: &Keys,
    epoch: &str,
    user: &str,
    after: Option<&str>,
    query: &'static str,
) -> Result<Page> {
    let key = keys.runner_activity_cursor_key();
    let after = after.map_or(Ok(0), |cursor| open(&key, epoch, user, cursor))?;
    let mut statement = db.prepare_cached(query)?;
    let mut rows = statement.query(params![user, after, PAGE + 1])?;
    let mut events = Vec::new();
    let mut more = false;
    while let Some(row) = rows.next()? {
        if events.len() == PAGE {
            more = true;
            break;
        }
        events.push(Event {
            sequence: row.get(0)?,
            timestamp: row.get(1)?,
            runner_id: parse_id(&row.get::<_, String>(2)?)?,
            kind: Kind::parse(&row.get::<_, String>(3)?)?,
        });
    }
    let next = events.last().map_or(after, |event| event.sequence);
    Ok(Page {
        events,
        next_cursor: seal(&key, epoch, user, next),
        more,
    })
}

pub(crate) fn verify(db: &Connection) -> anyhow::Result<()> {
    let epoch = epoch(db)?;
    let valid_epoch = epoch.len() == 32
        && epoch
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    anyhow::ensure!(valid_epoch, "invalid private runner activity epoch");
    verify_history(db, "runner_activity", "runners")
}

pub(crate) fn verify_deployment(db: &Connection) -> anyhow::Result<()> {
    verify_history(db, "deployment_runner_activity", "deployment_runners")
}

fn verify_history(
    db: &Connection,
    activity: &'static str,
    runners: &'static str,
) -> anyhow::Result<()> {
    let query = format!(
        "SELECT EXISTS(
           SELECT 1 FROM {activity} a LEFT JOIN {runners} r ON r.id=a.runner_id
           WHERE a.user_id IS NOT r.owner)
         OR EXISTS(SELECT user_id FROM {activity} GROUP BY user_id HAVING max(sequence)<>count(*))
         OR EXISTS(
           SELECT 1 FROM (
             SELECT timestamp,lag(timestamp) OVER(PARTITION BY user_id ORDER BY sequence) AS prior
             FROM {activity})
           WHERE timestamp<prior)
         OR EXISTS(
           SELECT 1 FROM (
             SELECT kind,lag(kind) OVER(PARTITION BY runner_id ORDER BY sequence) AS prior
             FROM {activity} WHERE kind IN ('connected','disconnected'))
           WHERE (kind='connected') IS (prior IS 'connected'))
         OR EXISTS(
           SELECT 1 FROM (
             SELECT kind,sum(kind='connected') OVER history AS opens,
                    sum(kind='disconnected') OVER history AS closes
             FROM {activity}
             WINDOW history AS (PARTITION BY runner_id ORDER BY sequence))
           WHERE kind='capabilities_changed' AND opens=closes)
         OR EXISTS(
           SELECT 1 FROM {runners} r WHERE r.revision-1 <> (
             SELECT count(*) FROM {activity} a WHERE a.runner_id=r.id
             AND a.kind IN ('pickup_paused','pickup_resumed')))
         OR EXISTS(
           SELECT 1 FROM (
             SELECT kind,row_number() OVER(PARTITION BY runner_id ORDER BY sequence) AS change
             FROM {activity} WHERE kind IN ('pickup_paused','pickup_resumed'))
           WHERE (kind='pickup_paused')<>(change%2=1))"
    );
    let invalid: bool = db.query_row(&query, [], |row| row.get(0))?;
    anyhow::ensure!(!invalid, "invalid private runner activity history");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_activity_pages_are_bounded_and_preserve_every_offset() {
        let keys = Keys::new(&"ac".repeat(32), "owner", "fixture-runner", None).unwrap();
        let mut store = Store::open(Path::new(":memory:"), keys, String::new(), None).unwrap();
        let runner = parse_id(RUNNER_ID).unwrap();
        for change in 0..101 {
            let paused = change % 2 == 0;
            assert!(
                store
                    .set_runner_pickup(
                        "owner",
                        runner,
                        crate::runner_pickup::SetPickup {
                            base_revision: change + 1,
                            paused,
                        }
                    )
                    .unwrap()
                    .1
            );
        }
        verify(&store.db).unwrap();
        let first = store.runner_activity("owner", None).unwrap();
        assert_eq!(first.events.len(), 100);
        assert_eq!(first.events[99].sequence, 100);
        assert!(first.more);
        let second = store
            .runner_activity("owner", Some(&first.next_cursor))
            .unwrap();
        assert_eq!(second.events.len(), 1);
        assert_eq!(second.events[0].sequence, 101);
        assert!(!second.more);
        let empty = store
            .runner_activity("owner", Some(&second.next_cursor))
            .unwrap();
        assert!(empty.events.is_empty());
        assert_eq!(empty.next_cursor, second.next_cursor);
        assert!(
            store
                .runner_activity("owner", Some(&"0".repeat(80)))
                .is_err()
        );
    }
    #[test]
    fn audit_failure_leaves_pickup_unchanged_and_inconsistent_history_is_rejected() {
        let keys = Keys::new(&"ac".repeat(32), "owner", "fixture-runner", None).unwrap();
        let mut store = Store::open(Path::new(":memory:"), keys, String::new(), None).unwrap();
        let runner = parse_id(RUNNER_ID).unwrap();
        let pause = |store: &mut Store| {
            store.set_runner_pickup(
                "owner",
                runner,
                crate::runner_pickup::SetPickup {
                    base_revision: 1,
                    paused: true,
                },
            )
        };
        store
            .db
            .execute_batch(
                "CREATE TEMP TRIGGER refusing_audit BEFORE INSERT ON runner_activity
             BEGIN SELECT RAISE(ABORT,'fixture audit write failed'); END;",
            )
            .unwrap();
        assert!(pause(&mut store).is_err());
        let initial = store.runner_pickup("owner", runner).unwrap();
        assert!(!initial.paused);
        assert_eq!(initial.revision, 1);
        assert!(
            store
                .runner_activity("owner", None)
                .unwrap()
                .events
                .is_empty()
        );
        store
            .db
            .execute_batch("DROP TRIGGER refusing_audit;")
            .unwrap();
        assert!(pause(&mut store).unwrap().1);
        verify(&store.db).unwrap();

        let member_bearer = format!("sk-shu-{}", "bd".repeat(32));
        let proof = hex::encode(execution_access::fingerprint(&member_bearer).unwrap());
        store
            .grant_member("owner", "colleague".into(), &proof)
            .unwrap();
        store
            .db
            .execute("UPDATE runner_activity SET user_id='colleague'", [])
            .unwrap();
        assert!(verify(&store.db).is_err());
    }
    #[test]
    fn timestamps_do_not_go_backwards_after_restart() {
        use std::sync::{
            Arc,
            atomic::{AtomicI64, Ordering},
        };

        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("runner-activity.db");
        let time = Arc::new(AtomicI64::new(10));
        let open = || {
            let now = time.clone();
            let keys = Keys::new(&"ac".repeat(32), "owner", "fixture-runner", None).unwrap();
            Store::open_at(
                &db,
                keys,
                String::new(),
                None,
                Box::new(move || now.load(Ordering::Relaxed)),
            )
            .unwrap()
        };
        let mut store = open();
        time.store(200, Ordering::Relaxed);
        store
            .declare(
                "fixture-runner",
                None,
                shunt::runner_declaration::Declaration::local_command(),
            )
            .unwrap();
        let recovery_clock: i64 = store
            .db
            .query_row("SELECT observed FROM recovery_clock", [], |row| row.get(0))
            .unwrap();
        assert!(
            recovery_clock < 200,
            "fixture must not rely on the recovery clock"
        );
        drop(store);
        time.store(20, Ordering::Relaxed);
        let restarted = open();
        let events = restarted.runner_activity("owner", None).unwrap().events;
        assert_eq!(
            events
                .iter()
                .map(|event| event.timestamp)
                .collect::<Vec<_>>(),
            [200, 200]
        );
        assert!(matches!(events[1].kind, Kind::Disconnected));
        verify(&restarted.db).unwrap();
    }

    #[test]
    fn failed_disconnect_is_retried_without_closing_a_replacement_generation() {
        let keys = Keys::new(&"ac".repeat(32), "owner", "fixture-runner", None).unwrap();
        let mut store = Store::open(Path::new(":memory:"), keys, String::new(), None).unwrap();
        let connect = |store: &mut Store| {
            store
                .declare_runner(
                    "fixture-runner",
                    None,
                    shunt::runner_declaration::Declaration::local_command(),
                )
                .unwrap()
        };
        let (runner, first) = connect(&mut store);
        let fail = |store: &Store| {
            store
                .db
                .execute_batch(
                    "CREATE TEMP TRIGGER refusing_disconnect BEFORE INSERT ON runner_activity
                 WHEN NEW.kind='disconnected'
                 BEGIN SELECT RAISE(ABORT,'fixture disconnect write failed'); END;",
                )
                .unwrap();
        };
        let recover = |store: &Store| {
            store
                .db
                .execute_batch("DROP TRIGGER refusing_disconnect;")
                .unwrap();
        };
        fail(&store);
        assert!(store.close_runner_stream(runner, first).is_err());
        assert!(!store.active_runner_generation(runner, first));
        let tick = store.tick().unwrap();
        assert!(!tick.dispatch_changed && tick.runner_activity_error.is_some());
        assert!(store.pending_runner_disconnects.contains_key(&runner));
        recover(&store);
        store.tick().unwrap();
        store.tick().unwrap();
        let page = store.runner_activity("owner", None).unwrap();
        assert_eq!(page.events.len(), 2);
        assert!(matches!(page.events[1].kind, Kind::Disconnected));

        let (_, second) = connect(&mut store);
        fail(&store);
        assert!(store.close_runner_stream(runner, second).is_err());
        recover(&store);
        let (_, replacement) = connect(&mut store);
        store.tick().unwrap();
        assert!(!store.close_runner_stream(runner, second).unwrap());
        assert!(store.active_runner_generation(runner, replacement));
        let events = store
            .runner_activity("owner", Some(&page.next_cursor))
            .unwrap()
            .events;
        let kinds: Vec<_> = events.iter().map(|event| event.kind.text()).collect();
        assert_eq!(kinds, ["connected", "disconnected", "connected"]);
        verify(&store.db).unwrap();
    }
    #[test]
    fn failed_disconnect_retry_does_not_mask_a_committed_dispatch_wake() {
        use super::super::recovery_tests::{Fixture, claim, issue};

        let fixture = Fixture::new();
        let mut store = fixture.open();
        let issue = issue(&mut store);
        let pending = claim(&mut store);
        store.tick().unwrap();
        let runner = parse_id(RUNNER_ID).unwrap();
        let generation = store.fixture_connection().revision().unwrap().0;
        store
            .db
            .execute_batch(
                "CREATE TEMP TRIGGER refusing_disconnect BEFORE INSERT ON runner_activity
             WHEN NEW.kind='disconnected'
             BEGIN SELECT RAISE(ABORT,'fixture disconnect write failed'); END;",
            )
            .unwrap();
        assert!(store.close_runner_stream(runner, generation).is_err());

        fixture.at(recovery::GRACE);
        let tick = store.tick().unwrap();
        assert!(tick.dispatch_changed, "committed expiry must wake dispatch");
        assert!(tick.runner_activity_error.is_some());
        let outcome: String = store
            .db
            .query_row(
                "SELECT recovery FROM runs WHERE id=? AND issue_id=?",
                params![pending.run_id.to_string(), issue.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(outcome, "launch_timeout");
        assert_eq!(store.pending_runner_disconnects[&runner].0, generation);
        assert!(
            !store.tick().unwrap().dispatch_changed,
            "the committed expiry wakes dispatch only once"
        );

        store
            .db
            .execute_batch("DROP TRIGGER refusing_disconnect;")
            .unwrap();
        let tick = store.tick().unwrap();
        assert!(!tick.dispatch_changed && tick.runner_activity_error.is_none());
        assert!(store.pending_runner_disconnects.is_empty());
        let events = store.runner_activity("test-user", None).unwrap().events;
        assert_eq!(events.len(), 2);
        assert!(matches!(events[1].kind, Kind::Disconnected));
    }
}
