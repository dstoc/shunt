//! Independently authenticated runners owned by a direct user.
use super::*;
use crate::runner_registration::{KeyStatus, Register, Registered, valid_bearer, valid_name};

pub(super) fn only_id(db: &Connection, owner: &str) -> Result<Option<Uuid>> {
    let mut db_query = db.prepare_cached("SELECT id FROM runners WHERE owner=? LIMIT 2")?;
    let mut rows = db_query.query([owner])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let first: String = row.get(0)?;
    if rows.next()?.is_some() {
        return Ok(None);
    }
    Ok(Some(parse_id(&first)?))
}

pub(super) fn run_runner(db: &Connection, run: &str) -> Result<Uuid> {
    parse_id(
        &db.query_row("SELECT runner FROM runs WHERE id=?", [run], |row| {
            row.get::<_, String>(0)
        })?,
    )
}

#[derive(Clone, Copy)]
pub(crate) struct Credential {
    pub runner: Uuid,
    pub generation: i64,
    pub retired: bool,
}

impl Credential {
    pub(crate) fn is_active_generation(self, runner: Uuid, generation: i64) -> bool {
        self.runner == runner && self.generation == generation && !self.retired
    }
}

pub(super) fn authenticate(db: &Connection, keys: &Keys, bearer: &str) -> Result<Credential> {
    if crate::deployment::attached(db)? {
        return crate::deployment::runner::authenticate(db, keys, bearer, true);
    }
    let locator = keys.runner_locator(bearer);
    let row = db
        .query_row(
            "SELECT runner,generation,retired,verifier FROM runner_credentials WHERE locator=?",
            [locator.as_ref()],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get::<_, Vec<u8>>(3)?,
                ))
            },
        )
        .optional()?;
    let (id, generation, retired, verifier) = row.ok_or(Error::Unauthorized)?;
    let id = parse_id(&id)?;
    keys.valid_runner(id, generation, bearer, &verifier)
        .then_some(Credential {
            runner: id,
            generation,
            retired,
        })
        .ok_or(Error::Unauthorized)
}

pub(super) fn authorize(db: &Connection, keys: &Keys, bearer: &str) -> Result<Uuid> {
    let credential = authenticate(db, keys, bearer)?;
    if credential.retired {
        return Err(Error::Unauthorized);
    }
    Ok(credential.runner)
}

pub(super) fn ensure_owned(db: &Connection, runner: Uuid, principal: &str) -> Result<()> {
    let owns: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runners WHERE id=? AND owner=?)",
        params![runner.to_string(), principal],
        |r| r.get(0),
    )?;
    if owns { Ok(()) } else { Err(Error::Missing) }
}

pub(super) fn active_user(db: &Connection, runner: Uuid) -> Result<String> {
    if crate::deployment::attached(db)? {
        return db.query_row(
            "SELECT u.id FROM registry.deployment_runners r
             JOIN main.deployment_instance_binding b ON b.singleton=1
             LEFT JOIN registry.deployment_memberships m ON m.instance=b.instance_id AND m.user_id=r.owner
             JOIN main.instance_users u ON u.id=CASE WHEN r.owner=b.owner_id THEN 'user' ELSE r.owner END
             WHERE r.id=? AND (r.owner=b.owner_id OR m.active=1) AND u.active=1",
            [runner.to_string()], |r| r.get(0),
        ).optional()?.ok_or(Error::Unauthorized);
    }
    db.query_row(
        "SELECT u.id FROM runners r JOIN instance_users u ON u.id=r.owner WHERE r.id=? AND u.active=1",
        [runner.to_string()], |r| r.get(0)
    ).optional()?.ok_or(Error::Unauthorized)
}

pub(super) fn configured_name(db: &Connection, runner: Uuid) -> Result<String> {
    let query = if crate::deployment::attached(db)? {
        "SELECT name FROM registry.deployment_runners WHERE id=?"
    } else {
        "SELECT name FROM runners WHERE id=?"
    };
    let name: String = db
        .query_row(query, [runner.to_string()], |row| row.get(0))
        .optional()?
        .ok_or(Error::InvalidActivity)?;
    if !valid_name(&name) {
        return Err(Error::InvalidActivity);
    }
    Ok(name)
}

fn insert(
    db: &Connection,
    keys: &Keys,
    id: Uuid,
    name: &str,
    bearer: &str,
    owner: &str,
) -> Result<()> {
    db.execute(
        "INSERT INTO runners(id,name,owner,seed_id) VALUES(?,?,?,?)",
        params![id.to_string(), name, owner, keys.fingerprint()],
    )?;
    insert_credential(db, keys, id, 1, bearer)
}

fn insert_credential(
    db: &Connection,
    keys: &Keys,
    id: Uuid,
    generation: i64,
    bearer: &str,
) -> Result<()> {
    let locator = keys.runner_locator(bearer);
    let verifier = keys.runner_verifier(id, generation, bearer);
    db.execute(
        "INSERT INTO runner_credentials(runner,generation,locator,verifier) VALUES(?,?,?,?)",
        params![
            id.to_string(),
            generation,
            locator.as_ref(),
            verifier.as_ref()
        ],
    )?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn fixture(db: &Connection, keys: &Keys, bearer: &str) -> Result<()> {
    let runner = parse_id(RUNNER_ID)?;
    let has_fixture: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runners WHERE id=?)",
        [runner.to_string()],
        |row| row.get(0),
    )?;
    if !has_fixture {
        insert(db, keys, runner, "runner", bearer, "user")?;
    }
    Ok(())
}

pub(crate) fn verify(db: &Connection) -> anyhow::Result<()> {
    let mut query = db.prepare("SELECT id,name,seed_id,owner FROM runners")?;
    let rows = query.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
        ))
    })?;
    for row in rows {
        let (id, name, seed, owner) = row?;
        let parsed = Uuid::parse_str(&id)?;
        anyhow::ensure!(
            parsed.get_version_num() == 4
                && parsed.get_variant() == uuid::Variant::RFC4122
                && parsed.to_string() == id
                && valid_name(&name)
                && seed.len() == 64
                && seed
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                && !owner.is_empty(),
            "invalid runner registration"
        );
    }
    let consistent: bool = db.query_row(
        "SELECT NOT EXISTS(
            SELECT 1 FROM runs r LEFT JOIN runners p ON p.id=r.runner
            WHERE p.id IS NULL OR r.runner_user<>p.owner OR (r.issue_id IS NULL AND r.seed_id<>p.seed_id)
               OR NOT EXISTS(SELECT 1 FROM instance_users u WHERE u.id=p.owner)
        ) AND NOT EXISTS(
            SELECT 1 FROM activity a LEFT JOIN runs r ON r.id=a.run_id
            WHERE a.kind IN ('agent_registered','local_stop_verified','local_stop_assumed')
              AND (r.id IS NULL OR a.actor<>r.runner)
        )",
        [],
        |row| row.get(0),
    )?;
    anyhow::ensure!(consistent, "inconsistent persisted runner ownership");
    let valid_credentials: bool = db.query_row(
        "SELECT NOT EXISTS(
            SELECT 1 FROM runners r WHERE NOT EXISTS(SELECT 1 FROM runner_credentials c WHERE c.runner=r.id)
        ) AND NOT EXISTS(
            SELECT 1 FROM runner_credentials c
            WHERE (c.generation>1 AND NOT EXISTS(
                SELECT 1 FROM runner_credentials p WHERE p.runner=c.runner AND p.generation=c.generation-1 AND p.retired=1
            )) OR (c.retired=1 AND EXISTS(
                SELECT 1 FROM runs r WHERE r.runner=c.runner AND r.runner_credential=c.generation
                AND r.finish IS NULL AND r.recovery IS NULL
            ))
        )", [], |row| row.get(0),
    )?;
    anyhow::ensure!(valid_credentials, "inconsistent runner credential history");
    Ok(())
}

pub(super) fn verify_seed(db: &Connection, keys: &Keys) -> anyhow::Result<()> {
    let mismatch: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runners WHERE seed_id<>?)",
        [keys.fingerprint()],
        |r| r.get(0),
    )?;
    anyhow::ensure!(!mismatch, "server seed must match the registered runner");
    Ok(())
}

#[derive(serde::Serialize, ts_rs::TS)]
pub(crate) struct RunnerInfo {
    pub(crate) id: Uuid,
    pub(crate) name: String,
    pub(crate) paused: bool,
    pub(crate) revision: i64,
    pub(crate) credential: KeyStatus,
}

impl Store {
    pub(crate) fn list_runners(&self, key: &str) -> Result<Vec<RunnerInfo>> {
        let owner = execution_access::direct_principal(&self.db, &self.keys, key)?;
        let mut query = self
            .db
            .prepare("SELECT id,name,paused,revision,c.generation,c.retired
                FROM runners r JOIN runner_credentials c ON c.runner=r.id
                WHERE r.owner=? AND c.generation=(SELECT max(generation) FROM runner_credentials WHERE runner=r.id)
                ORDER BY name")?;
        let rows = query.query_map([owner.id()], |row| {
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
                id: parse_id(&id)?,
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

    pub(crate) fn change_runner_key(
        &mut self,
        key: &str,
        runner: Uuid,
        generation: i64,
        replacement: Option<&str>,
    ) -> Result<KeyStatus> {
        if generation < 1 || replacement.is_some_and(|bearer| !valid_bearer(bearer)) {
            return Err(Error::Invalid("invalid runner key or generation"));
        }
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let user = execution_access::direct_principal(&tx, &self.keys, key)?;
        ensure_owned(&tx, runner, user.id())?;
        let id = runner.to_string();
        let (current, retired): (i64, bool) = tx.query_row(
            "SELECT generation,retired FROM runner_credentials WHERE runner=? ORDER BY generation DESC LIMIT 1",
            [&id], |row| Ok((row.get(0)?, row.get(1)?)),
        )?;

        let next = if let Some(bearer) = replacement {
            let expected = generation
                .checked_add(1)
                .ok_or(Error::Conflict("runner key generation exhausted"))?;
            let locator = self.keys.runner_locator(bearer);
            let exists = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM runner_credentials WHERE locator=?)",
                [locator.as_ref()],
                |row| row.get::<_, bool>(0),
            )?;
            if exists
                && current == expected
                && !retired
                && authenticate(&tx, &self.keys, bearer)
                    .is_ok_and(|credential| credential.is_active_generation(runner, expected))
            {
                return Ok(KeyStatus {
                    generation: current,
                    revoked: false,
                });
            }
            if current != generation {
                return Err(Error::Conflict("runner key generation changed"));
            }
            if exists {
                return Err(Error::Conflict("runner key already registered"));
            }
            restore::allow_work(&tx)?;
            Some((expected, bearer))
        } else {
            if current != generation {
                return Err(Error::Conflict("runner key generation changed"));
            }
            if retired {
                return Ok(KeyStatus {
                    generation,
                    revoked: true,
                });
            }
            None
        };

        tx.execute(
            "UPDATE runner_credentials SET retired=1 WHERE runner=? AND generation=?",
            params![id, generation],
        )?;
        tx.execute("DELETE FROM runner_backoff WHERE runner=?", [&id])?;
        let runs = tx
            .prepare(
                "SELECT id FROM runs WHERE runner=? AND runner_credential=? AND issue_id IS NULL
             AND finish IS NULL AND recovery IS NULL ORDER BY id",
            )?
            .query_map(params![id, generation], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for run in runs {
            agent_controls::cancel_active_run(&tx, &run, user.id())?;
        }
        if let Some((generation, bearer)) = next {
            insert_credential(&tx, &self.keys, runner, generation, bearer)?;
        }
        runner_activity::disconnect(&tx, runner, (self.clock)())?;
        tx.commit()?;
        Arc::make_mut(&mut self.connections).remove(&runner);
        self.dispatch_changed = true;
        Ok(KeyStatus {
            generation: next.map_or(generation, |(next, _)| next),
            revoked: next.is_none(),
        })
    }

    pub(crate) fn register_runner(&mut self, key: &str, request: Register) -> Result<Registered> {
        if crate::deployment::attached(&self.db)? {
            return Err(Error::Unauthorized);
        }
        if !valid_name(&request.name) || !valid_bearer(&request.bearer) {
            return Err(Error::Invalid("invalid runner name or key format"));
        }
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let owner = execution_access::direct_principal(&tx, &self.keys, key)?;
        let existing = tx
            .query_row(
                "SELECT id FROM runners WHERE owner=? AND name=?",
                params![owner.id(), request.name],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if let Some(id) = existing {
            let id = parse_id(&id)?;
            if !authorize(&tx, &self.keys, &request.bearer).is_ok_and(|owner| owner == id) {
                return Err(Error::Conflict("runner name already registered"));
            }
            return Ok(Registered {
                id,
                name: request.name,
            });
        }
        let locator = self.keys.runner_locator(&request.bearer);
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM runner_credentials WHERE locator=?)",
            [locator.as_ref()],
            |row| row.get::<_, bool>(0),
        )? {
            return Err(Error::Conflict("runner key already registered"));
        }
        restore::allow_work(&tx)?;
        let id = Uuid::new_v4();
        insert(
            &tx,
            &self.keys,
            id,
            &request.name,
            &request.bearer,
            owner.id(),
        )?;
        tx.commit()?;
        Ok(Registered {
            id,
            name: request.name,
        })
    }
}

impl Store {
    /// Copy the scoped provenance needed by local foreign keys, never by authority.
    /// A deployment runner is authenticated and its pickup state is read globally.
    pub(crate) fn prepare_deployment_runner(
        &mut self,
        runner: Credential,
        connection: &RunnerConnection,
    ) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM registry.deployment_runner_credentials
             WHERE runner=? AND generation=? AND retired=0)",
            params![runner.runner.to_string(), runner.generation],
            |row| row.get::<_, bool>(0),
        )? {
            return Err(Error::Unauthorized);
        }
        let owner = active_user(&tx, runner.runner)?;
        let declaration = connection
            .declaration()
            .ok_or(Error::CapabilityUnavailable)?;
        let mut knows = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM projects WHERE id=?)")?;
        for project in declaration
            .profile_scopes()
            .filter_map(|scope| scope.project_id.as_deref())
            .chain(
                declaration
                    .enabled_agents()
                    .into_iter()
                    .flatten()
                    .map(|scope| scope.project_id.as_str()),
            )
        {
            if !knows.query_row([project], |row| row.get::<_, bool>(0))? {
                return Err(Error::Invalid("enabled agent project is unknown"));
            }
        }
        drop(knows);
        let id = runner.runner.to_string();
        tx.execute(
            "INSERT INTO main.runners(id,name,owner,seed_id)
             SELECT id,name,?2,?3 FROM registry.deployment_runners WHERE id=?1
             ON CONFLICT(id) DO NOTHING",
            params![id, owner, self.keys.fingerprint()],
        )?;
        // Global authority is already fenced. Settle this runner's old live
        // attempts before retiring their local provenance, but retain exact
        // process stop debt. Clear the unique active slot before inserting the
        // newly authoritative generation.
        let settled = settle_retired_runs(&tx, Some(&id), None)?;
        tx.execute(
            "UPDATE main.runner_credentials AS local SET retired=1
             WHERE local.runner=?1 AND local.retired=0 AND EXISTS (
                 SELECT 1 FROM registry.deployment_runner_credentials global
                 WHERE (global.runner,global.generation)=(local.runner,local.generation)
                   AND global.retired=1
             )",
            [&id],
        )?;
        tx.execute(
            "INSERT INTO main.runner_credentials(runner,generation,locator,verifier,retired)
             SELECT runner,generation,randomblob(32),zeroblob(32),retired
             FROM registry.deployment_runner_credentials WHERE runner=?1
             ON CONFLICT(runner,generation) DO NOTHING",
            [&id],
        )?;
        tx.commit()?;
        self.dispatch_changed |= settled;
        Ok(())
    }

    pub(crate) fn settled_stop_holds(&self, runner: Credential) -> Result<Vec<String>> {
        // A restored copy must still prove the original deployment is fenced.
        if restore::identity(&self.db)?.is_some() {
            return Ok(Vec::new());
        }
        let mut query = self.db.prepare_cached(
            "SELECT id FROM runs WHERE runner=? AND runner_credential=? AND stop_pending=1 AND issue_id IS NULL
             AND (finish IS NOT NULL OR recovery IS NOT NULL) AND settlement_sequence IS NOT NULL
             ORDER BY id",
        )?;
        Ok(query
            .query_map(
                params![runner.runner.to_string(), runner.generation],
                |row| row.get(0),
            )?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn release_startup_holds(
        &mut self,
        runner: Credential,
        runs: &[String],
    ) -> Result<()> {
        if runs.is_empty() {
            return Ok(());
        }
        let tx = self.db.transaction()?;
        restore::allow_work(&tx)?;
        let runner_id = runner.runner.to_string();
        for run in runs {
            let changed = tx.execute(
                "UPDATE runs SET stop_pending=0
                 WHERE id=? AND runner=? AND runner_credential=? AND stop_pending=1 AND issue_id IS NULL
                   AND (finish IS NOT NULL OR recovery IS NOT NULL) AND settlement_sequence IS NOT NULL",
                params![run, runner_id, runner.generation],
            )?;
            if changed != 1 {
                return Err(Error::Conflict("settled runner hold changed"));
            }
            agents::run_event(&tx, "local_stop_assumed", &runner_id, run)?;
        }
        // The attached registry charge is updated by the run trigger in this transaction.
        tx.commit()?;
        self.dispatch_changed = true;
        Ok(())
    }

    pub(crate) fn project_deployment_runner(
        &mut self,
        runner: Uuid,
        connection: Option<RunnerConnection>,
    ) {
        let connections = Arc::make_mut(&mut self.connections);
        if let Some(connection) = connection {
            connections.insert(runner, connection);
        } else {
            connections.remove(&runner);
        }
    }
}

/// A retired deployment credential fences existing run access immediately,
/// even if the affected instance has not recorded local cancellation yet.
pub(super) fn require_live_generation(db: &Connection, id: &str) -> Result<()> {
    if !crate::deployment::attached(db)? {
        return Ok(());
    }
    restore::allow_work(db)?;
    require_registry_generation(db, id)
}

/// Terminal reports settle existing work; they do not authorize dispatch.
pub(super) fn require_settlement_generation(db: &Connection, id: &str) -> Result<()> {
    if !crate::deployment::attached(db)? {
        return Ok(());
    }
    require_registry_generation(db, id)
}

fn require_registry_generation(db: &Connection, id: &str) -> Result<()> {
    if !db.query_row(
        "SELECT EXISTS(
               SELECT 1 FROM registry.deployment_runner_charges a
               JOIN registry.deployment_runner_credentials c
                 ON (c.runner,c.generation)=(a.runner_id,a.credential_generation)
               JOIN main.deployment_instance_binding b ON b.instance_id=a.instance
               WHERE a.run_id=? AND c.retired=0
             )",
        [id],
        |row| row.get::<_, bool>(0),
    )? {
        return Err(Error::Unauthorized);
    }
    Ok(())
}

pub(super) fn settle_retired_deployment_runs(tx: &Transaction<'_>) -> Result<bool> {
    if !crate::deployment::attached(tx)? {
        return Ok(false);
    }
    settle_retired_runs(tx, None, None)
}

// Called only by ownership after authenticating both the generation and the
// named execution's pending stop. A background cleanup batch is not a receipt.
pub(super) fn settle_reported_retired_run(
    tx: &Transaction<'_>,
    runner: &str,
    run: &str,
) -> Result<()> {
    if crate::deployment::attached(tx)? {
        settle_retired_runs(tx, Some(runner), Some(run))?;
    }
    Ok(())
}

fn settle_retired_runs(
    tx: &Transaction<'_>,
    runner: Option<&str>,
    run: Option<&str>,
) -> Result<bool> {
    let runs = tx.prepare(
        "SELECT r.id,r.runner_user FROM main.runs r
         JOIN registry.deployment_runner_credentials c ON (c.runner,c.generation)=(r.runner,r.runner_credential)
         WHERE r.issue_id IS NULL AND r.finish IS NULL AND r.recovery IS NULL AND c.retired=1
           AND (?1 IS NULL OR r.runner=?1) AND (?2 IS NULL OR r.id=?2)
         ORDER BY r.id LIMIT CASE WHEN ?1 IS NULL THEN 32 ELSE -1 END",
    )?.query_map(params![runner, run], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, actor) in &runs {
        agent_controls::cancel_active_run(tx, id, actor)?;
    }
    Ok(!runs.is_empty())
}
