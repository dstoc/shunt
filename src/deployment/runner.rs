//! Deployment runner keys are authoritative here. An instance records local
//! provenance for a run, but can never mint an independent credential.
use super::Registry;
use crate::{
    auth::Keys,
    runner_registration::{KeyStatus, Register, Registered, valid_bearer, valid_name},
    store::{
        Error,
        runner_registry::{Credential, RunnerInfo},
    },
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use uuid::Uuid;

type Result<T> = std::result::Result<T, Error>;

fn credential_select(attached: bool) -> &'static str {
    if attached {
        "SELECT runner,generation,retired,verifier FROM registry.deployment_runner_credentials WHERE locator=?"
    } else {
        "SELECT runner,generation,retired,verifier FROM main.deployment_runner_credentials WHERE locator=?"
    }
}

pub(crate) fn authenticate(
    db: &Connection,
    keys: &Keys,
    bearer: &str,
    attached: bool,
) -> Result<Credential> {
    let locator = keys.runner_locator(bearer);
    let row = db
        .query_row(credential_select(attached), [locator.as_ref()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, bool>(2)?,
                r.get::<_, Vec<u8>>(3)?,
            ))
        })
        .optional()?
        .ok_or(Error::Unauthorized)?;
    let runner: Uuid = row.0.parse().map_err(|_| Error::InvalidActivity)?;
    if !keys.valid_runner(runner, row.1, bearer, &row.3) {
        return Err(Error::Unauthorized);
    }
    Ok(Credential {
        runner,
        generation: row.1,
        retired: row.2,
    })
}

fn direct(db: &Connection, keys: &Keys, bearer: &str) -> Result<String> {
    super::member_keys::direct(db, keys, bearer).map(|(owner, _)| owner)
}

impl Registry {
    pub(crate) fn authenticate_runner(&self, keys: &Keys, bearer: &str) -> Result<Credential> {
        authenticate(&self.db, keys, bearer, false)
    }

    pub(crate) fn runner_reservations(
        &self,
        runner: Uuid,
    ) -> Result<Vec<crate::store::dispatch::Reservation>> {
        crate::store::dispatch::Reservation::read_registry(&self.db, runner)
    }

    pub(crate) fn launch_instance(&self, runner: Uuid, request: Uuid) -> Result<Option<super::Id>> {
        let id: Option<String> = self
            .db
            .query_row(
                "SELECT instance FROM deployment_runner_charges WHERE runner_id=? AND request_id=?",
                params![runner.to_string(), request.to_string()],
                |r| r.get(0),
            )
            .optional()?;
        id.map(|id| id.parse().map_err(|_| Error::InvalidActivity))
            .transpose()
    }

    pub(crate) fn register_runner(
        &mut self,
        keys: &Keys,
        actor: &str,
        request: Register,
    ) -> Result<Registered> {
        if !valid_name(&request.name) || !valid_bearer(&request.bearer) {
            return Err(Error::Invalid("invalid runner name or key format"));
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let owner = direct(&tx, keys, actor)?;
        let existing = tx
            .query_row(
                "SELECT id FROM deployment_runners WHERE owner=? AND name=?",
                params![owner, request.name],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if let Some(id) = existing {
            let id: Uuid = id.parse().map_err(|_| Error::InvalidActivity)?;
            if !authenticate(&tx, keys, &request.bearer, false)
                .is_ok_and(|c| c.runner == id && !c.retired)
            {
                return Err(Error::Conflict("runner name already registered"));
            }
            return Ok(Registered {
                id,
                name: request.name,
            });
        }
        let locator = keys.runner_locator(&request.bearer);
        let seen: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM deployment_runner_credentials WHERE locator=?)",
            [locator.as_ref()],
            |row| row.get(0),
        )?;
        if seen {
            return Err(Error::Conflict("runner key already registered"));
        }
        let id = Uuid::new_v4();
        let proof = keys.runner_verifier(id, 1, &request.bearer);
        tx.execute(
            "INSERT INTO deployment_runners(id,owner,name) VALUES(?,?,?)",
            params![id.to_string(), owner, request.name],
        )?;
        tx.execute(
            "INSERT INTO deployment_runner_credentials(runner,generation,locator,verifier) VALUES(?,1,?,?)",
            params![id.to_string(), locator.as_ref(), proof.as_ref()],
        )?;
        tx.commit()?;
        Ok(Registered {
            id,
            name: request.name,
        })
    }

    pub(crate) fn list_runners(&self, keys: &Keys, actor: &str) -> Result<Vec<RunnerInfo>> {
        let owner = direct(&self.db, keys, actor)?;
        let mut query = self.db.prepare(
            "SELECT r.id,r.name,r.paused,r.revision,c.generation,c.retired
             FROM deployment_runners r JOIN deployment_runner_credentials c ON c.runner=r.id
             WHERE r.owner=? AND c.generation=(SELECT max(generation) FROM deployment_runner_credentials WHERE runner=r.id)
             ORDER BY r.name",
        )?;
        let rows = query.query_map([owner], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })?;
        rows.map(|row| {
            let (id, name, paused, revision, generation, revoked) = row?;
            Ok(RunnerInfo {
                id: id.parse().map_err(|_| Error::InvalidActivity)?,
                name,
                paused,
                revision,
                credential: KeyStatus {
                    generation,
                    revoked,
                },
            })
        })
        .collect()
    }

    pub(crate) fn locate_stop(
        &self,
        keys: &Keys,
        bearer: &str,
        id: Uuid,
    ) -> Result<Option<super::Id>> {
        let credential = authenticate(&self.db, keys, bearer, false)?;
        self.locate_run(id, Some((credential.runner, credential.generation)))
    }

    pub(crate) fn locate_run(
        &self,
        id: Uuid,
        reporter: Option<(Uuid, i64)>,
    ) -> Result<Option<super::Id>> {
        let id = id.to_string();
        let instance: Option<String> = if let Some((runner, generation)) = reporter {
            self.db.query_row(
                "SELECT instance FROM deployment_runner_charges WHERE run_id=? AND runner_id=? AND credential_generation=?",
                params![id, runner.to_string(), generation],
                |row| row.get(0),
            ).optional()?
        } else {
            self.db
                .query_row(
                    "SELECT instance FROM deployment_runner_charges WHERE run_id=?",
                    [id],
                    |row| row.get(0),
                )
                .optional()?
        };
        instance
            .map(|id| id.parse().map_err(|_| Error::InvalidActivity))
            .transpose()
    }

    pub(crate) fn stop_hold_instances(&self, runner: Credential) -> Result<Vec<super::Id>> {
        let mut query = self.db.prepare_cached(
            "SELECT DISTINCT instance FROM deployment_runner_charges
             WHERE runner_id=? AND credential_generation=? AND charged=1 AND stop_pending=1
             ORDER BY instance",
        )?;
        let rows = query.query_map(
            params![runner.runner.to_string(), runner.generation],
            |row| row.get::<_, String>(0),
        )?;
        rows.map(|row| row?.parse().map_err(|_| Error::InvalidActivity))
            .collect()
    }

    pub(crate) fn stop_holds(&self, keys: &Keys, bearer: &str) -> Result<Vec<Uuid>> {
        let credential = authenticate(&self.db, keys, bearer, false)?;
        let mut query = self.db.prepare(
            "SELECT run_id FROM deployment_runner_charges WHERE runner_id=? AND credential_generation=? AND stop_pending=1 ORDER BY run_id",
        )?;
        let rows = query.query_map(
            params![credential.runner.to_string(), credential.generation],
            |row| row.get::<_, String>(0),
        )?;
        rows.map(|row| row?.parse().map_err(|_| Error::InvalidActivity))
            .collect()
    }
}

fn read_pickup(db: &Connection, owner: &str, runner: Uuid) -> Result<crate::runner_pickup::Pickup> {
    db.query_row(
        "SELECT paused,revision FROM deployment_runners WHERE id=? AND owner=?",
        params![runner.to_string(), owner],
        |row| {
            Ok(crate::runner_pickup::Pickup {
                paused: row.get(0)?,
                revision: row.get(1)?,
            })
        },
    )
    .optional()?
    .ok_or(Error::Missing)
}

impl Registry {
    pub(crate) fn runner_pickup(
        &self,
        keys: &Keys,
        actor: &str,
        runner: Uuid,
        now: i64,
    ) -> Result<crate::runner_pickup::PickupStatus> {
        let tx = self.db.unchecked_transaction()?;
        let owner = direct(&tx, keys, actor)?;
        let pickup = read_pickup(&tx, &owner, runner)?;
        Ok(
            pickup.with_backoff(crate::store::runner_backoff::registry_active_until(
                &tx, runner, now, "main",
            )?),
        )
    }

    pub(crate) fn set_runner_pickup(
        &mut self,
        keys: &Keys,
        actor: &str,
        runner: Uuid,
        body: crate::runner_pickup::SetPickup,
    ) -> Result<crate::runner_pickup::Pickup> {
        use crate::store::runner_activity::Kind;
        if body.base_revision < 1 {
            return Err(Error::Invalid("expected a positive runner pickup revision"));
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let owner = direct(&tx, keys, actor)?;
        let current = read_pickup(&tx, &owner, runner)?;
        let next = body.base_revision.checked_add(1);
        if current.paused == body.paused
            && (current.revision == body.base_revision || Some(current.revision) == next)
        {
            return Ok(current);
        }
        if current.revision != body.base_revision {
            return Err(Error::Conflict(
                "stale runner pickup revision; inspect the runner again",
            ));
        }
        let revision = next.ok_or(Error::Conflict("runner pickup revision exhausted"))?;
        tx.execute(
            "UPDATE deployment_runners SET paused=?,revision=? WHERE id=?",
            params![body.paused, revision, runner.to_string()],
        )?;
        record(
            &tx,
            runner,
            if body.paused {
                Kind::PickupPaused
            } else {
                Kind::PickupResumed
            },
        )?;
        tx.commit()?;
        Ok(crate::runner_pickup::Pickup {
            paused: body.paused,
            revision,
        })
    }

    pub(crate) fn runner_activity(
        &self,
        keys: &Keys,
        actor: &str,
        after: Option<&str>,
    ) -> Result<crate::store::runner_activity::Page> {
        use crate::store::runner_activity::{DEPLOYMENT_PAGE, page};
        let owner = direct(&self.db, keys, actor)?;
        // Use both deployment and restore identity: a cursor is not portable
        // to another deployment under the same seed or to a restored copy.
        let epoch: String = self.db.query_row(
            "SELECT 'deployment:'||deployment_id||':'||coalesce(restore_epoch,'') FROM deployment_meta WHERE singleton=1",
            [], |row| row.get(0),
        )?;
        page(&self.db, keys, &epoch, &owner, after, DEPLOYMENT_PAGE)
    }
}

fn record(db: &Connection, runner: Uuid, kind: crate::store::runner_activity::Kind) -> Result<()> {
    use std::time::{SystemTime, UNIX_EPOCH};
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::InvalidActivity)?
        .as_secs() as i64;
    let changed = db.execute(
        "INSERT INTO deployment_runner_activity(user_id,sequence,timestamp,runner_id,kind)
         SELECT owner,coalesce((SELECT max(sequence) FROM deployment_runner_activity WHERE user_id=r.owner),0)+1,
                max(?2,coalesce((SELECT timestamp FROM deployment_runner_activity WHERE user_id=r.owner
                                 ORDER BY sequence DESC LIMIT 1),0)),id,?3
         FROM deployment_runners r WHERE id=?1",
        params![runner.to_string(), timestamp, kind.text()],
    )?;
    if changed != 1 {
        return Err(Error::Missing);
    }
    Ok(())
}

impl Registry {
    pub(crate) fn change_runner_key(
        &mut self,
        keys: &Keys,
        actor: &str,
        runner: Uuid,
        generation: i64,
        replacement: Option<&str>,
    ) -> Result<KeyStatus> {
        if generation < 1 || replacement.is_some_and(|bearer| !valid_bearer(bearer)) {
            return Err(Error::Invalid("invalid runner key or generation"));
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let owner = direct(&tx, keys, actor)?;
        read_pickup(&tx, &owner, runner)?;
        let id = runner.to_string();
        let (current, retired): (i64, bool) = tx.query_row(
            "SELECT generation,retired FROM deployment_runner_credentials
             WHERE runner=? ORDER BY generation DESC LIMIT 1",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if let Some(bearer) = replacement {
            let next = generation
                .checked_add(1)
                .ok_or(Error::Conflict("runner key generation exhausted"))?;
            if current == next
                && !retired
                && authenticate(&tx, keys, bearer, false)
                    .is_ok_and(|credential| credential.is_active_generation(runner, next))
            {
                return Ok(KeyStatus {
                    generation: next,
                    revoked: false,
                });
            }
            if current != generation {
                return Err(Error::Conflict("runner key generation changed"));
            }
            let locator = keys.runner_locator(bearer);
            if tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM deployment_runner_credentials WHERE locator=?)",
                [locator.as_ref()],
                |row| row.get::<_, bool>(0),
            )? {
                return Err(Error::Conflict("runner key already registered"));
            }
            tx.execute(
                "UPDATE deployment_runner_credentials SET retired=1 WHERE runner=? AND generation=?",
                params![id, generation],
            )?;
            tx.execute(
                "DELETE FROM deployment_runner_backoff WHERE runner=?",
                [&id],
            )?;
            let verifier = keys.runner_verifier(runner, next, bearer);
            tx.execute(
                "INSERT INTO deployment_runner_credentials(runner,generation,locator,verifier) VALUES(?,?,?,?)",
                params![id, next, locator.as_ref(), verifier.as_ref()],
            )?;
            disconnect(&tx, runner)?;
            tx.commit()?;
            return Ok(KeyStatus {
                generation: next,
                revoked: false,
            });
        }
        if current != generation {
            return Err(Error::Conflict("runner key generation changed"));
        }
        if !retired {
            tx.execute(
                "UPDATE deployment_runner_credentials SET retired=1 WHERE runner=? AND generation=?",
                params![id, generation],
            )?;
            tx.execute(
                "DELETE FROM deployment_runner_backoff WHERE runner=?",
                [&id],
            )?;
            disconnect(&tx, runner)?;
            tx.commit()?;
        }
        Ok(KeyStatus {
            generation,
            revoked: true,
        })
    }

    pub(crate) fn runner_backoff_clock(&self) -> Result<crate::store::runner_backoff::Clock> {
        crate::store::runner_backoff::Clock::anchored(self.db.query_row(
            "SELECT observed FROM deployment_backoff_clock WHERE singleton=1",
            [],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn observe_runner_backoff(&mut self, runner: Uuid, now: i64) -> Result<bool> {
        let Some(active) = self
            .db
            .query_row(
                "SELECT b.until>max(?2,clock.observed)
             FROM deployment_runner_backoff b
             JOIN deployment_runner_credentials c USING(runner,generation)
             CROSS JOIN deployment_backoff_clock clock
             WHERE b.runner=?1 AND c.retired=0 AND clock.singleton=1",
                params![runner.to_string(), now],
                |row| row.get::<_, bool>(0),
            )
            .optional()?
        else {
            return Ok(false);
        };
        // Record the expiry boundary too: a later backward clock or restart
        // must not resurrect a hold that has already stopped gating pickup.
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE deployment_backoff_clock SET observed=?1 WHERE singleton=1 AND observed<?1",
            [now],
        )?;
        if !active {
            tx.execute(
                "DELETE FROM deployment_runner_backoff WHERE runner=?",
                [runner.to_string()],
            )?;
        }
        tx.commit()?;
        Ok(active)
    }

    pub(crate) fn note_runner_connected(
        &mut self,
        runner: Credential,
        changed: bool,
        report: Option<u16>,
        now: i64,
    ) -> Result<()> {
        use crate::store::runner_activity::Kind;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(seconds) = report {
            crate::store::runner_backoff::record_registry(&tx, runner, now, seconds)?;
        }
        let runner = runner.runner;
        if !connected(&tx, runner)? {
            record(&tx, runner, Kind::Connected)?;
        } else if changed {
            record(&tx, runner, Kind::CapabilitiesChanged)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn note_runner_disconnected(&mut self, runner: Uuid) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        disconnect(&tx, runner)?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn reconcile_runner_connections(&mut self) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rows = tx
            .prepare(
                "SELECT r.id FROM deployment_runners r WHERE (
               SELECT kind FROM deployment_runner_activity WHERE runner_id=r.id
               AND kind IN ('connected','disconnected') ORDER BY sequence DESC LIMIT 1
             )='connected' ORDER BY r.owner,r.id",
            )?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for runner in rows {
            disconnect(&tx, runner.parse().map_err(|_| Error::InvalidActivity)?)?;
        }
        tx.commit()?;
        Ok(())
    }
}

fn connected(db: &Connection, runner: Uuid) -> Result<bool> {
    Ok(db
        .query_row(
            "SELECT kind='connected' FROM deployment_runner_activity
         WHERE runner_id=? AND kind IN ('connected','disconnected')
         ORDER BY sequence DESC LIMIT 1",
            [runner.to_string()],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(false))
}

fn disconnect(db: &Connection, runner: Uuid) -> Result<()> {
    if connected(db, runner)? {
        record(
            db,
            runner,
            crate::store::runner_activity::Kind::Disconnected,
        )?;
    }
    Ok(())
}

impl Registry {
    pub(super) fn verify_runner_inventory(&self) -> anyhow::Result<()> {
        let invalid: bool = self.db.query_row(
            "SELECT EXISTS(
               SELECT 1 FROM deployment_runners r LEFT JOIN deployment_runner_credentials c ON c.runner=r.id
               GROUP BY r.id HAVING count(c.generation)=0 OR max(c.generation)<>count(c.generation)
             ) OR EXISTS(
               SELECT 1 FROM deployment_runner_credentials c
               WHERE c.retired=0 AND EXISTS(
                 SELECT 1 FROM deployment_runner_credentials n WHERE n.runner=c.runner AND n.generation>c.generation
               )
             )",
            [], |row| row.get(0),
        )?;
        anyhow::ensure!(!invalid, "invalid deployment runner credential history");
        let mut records = self.db.prepare("SELECT id,name FROM deployment_runners")?;
        let mut rows = records.query([])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let name: String = row.get(1)?;
            anyhow::ensure!(
                id.parse::<Uuid>().is_ok_and(|uuid| uuid.to_string() == id) && valid_name(&name),
                "invalid deployment runner identity"
            );
        }
        Ok(())
    }
}
