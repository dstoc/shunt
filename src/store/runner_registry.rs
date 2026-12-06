//! Independently authenticated runners owned by the direct owner.
use super::*;
use crate::runner_registration::{Register, Registered, valid_bearer, valid_name};

pub(super) fn only_id(db: &Connection) -> Result<Option<Uuid>> {
    let mut db_query = db.prepare_cached("SELECT id FROM runners LIMIT 2")?;
    let mut rows = db_query.query([])?;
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

pub(super) fn authorize(db: &Connection, keys: &Keys, bearer: &str) -> Result<Uuid> {
    let locator = keys.runner_locator(bearer);
    let row = db
        .query_row(
            "SELECT id,verifier FROM runners WHERE locator=?",
            [locator.as_ref()],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?)),
        )
        .optional()?;
    let (id, verifier) = row.ok_or(Error::Unauthorized)?;
    let id = parse_id(&id)?;
    keys.valid_runner(id, bearer, &verifier)
        .then_some(id)
        .ok_or(Error::Unauthorized)
}

fn insert(db: &Connection, keys: &Keys, id: Uuid, name: &str, bearer: &str) -> Result<()> {
    let locator = keys.runner_locator(bearer);
    let verifier = keys.runner_verifier(id, bearer);
    db.execute(
        "INSERT INTO runners(id,name,owner,seed_id,locator,verifier) VALUES(?,?,'user',?,?,?)",
        params![
            id.to_string(),
            name,
            keys.fingerprint(),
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
        insert(db, keys, runner, "runner", bearer)?;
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
                && owner == "user",
            "invalid runner registration"
        );
    }
    let consistent: bool = db.query_row(
        "SELECT NOT EXISTS(
            SELECT 1 FROM runs r LEFT JOIN runners p ON p.id=r.runner
            WHERE p.id IS NULL OR (r.issue_id IS NULL AND r.seed_id<>p.seed_id)
        ) AND NOT EXISTS(
            SELECT 1 FROM activity a LEFT JOIN runs r ON r.id=a.run_id
            WHERE a.kind IN ('agent_registered','local_stop_verified')
              AND (r.id IS NULL OR a.actor<>r.runner)
        )",
        [],
        |row| row.get(0),
    )?;
    anyhow::ensure!(consistent, "inconsistent persisted runner ownership");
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
    id: Uuid,
    name: String,
    paused: bool,
    revision: i64,
}

impl Store {
    pub(crate) fn list_runners(&self, key: &str) -> Result<Vec<RunnerInfo>> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        let mut query = self
            .db
            .prepare("SELECT id,name,paused,revision FROM runners ORDER BY name")?;
        let rows = query.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
            ))
        })?;
        rows.map(|row| {
            let (id, name, paused, revision) = row?;
            Ok(RunnerInfo {
                id: parse_id(&id)?,
                name,
                paused,
                revision,
            })
        })
        .collect()
    }

    pub(crate) fn register_runner(&mut self, key: &str, request: Register) -> Result<Registered> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        if !valid_name(&request.name) || !valid_bearer(&request.bearer) {
            return Err(Error::Invalid("invalid runner name or key format"));
        }
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let existing = tx
            .query_row(
                "SELECT id FROM runners WHERE name=?",
                [&request.name],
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
            "SELECT EXISTS(SELECT 1 FROM runners WHERE locator=?)",
            [locator.as_ref()],
            |row| row.get::<_, bool>(0),
        )? {
            return Err(Error::Conflict("runner key already registered"));
        }
        restore::allow_work(&tx)?;
        let id = Uuid::new_v4();
        insert(&tx, &self.keys, id, &request.name, &request.bearer)?;
        tx.commit()?;
        Ok(Registered {
            id,
            name: request.name,
        })
    }
}
