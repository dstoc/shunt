//! The first release has one persisted runner owned by the direct owner.
use super::*;
use crate::runner_registration::{Register, Registered, valid_bearer, valid_name};

pub(super) fn id(db: &Connection) -> Result<Option<Uuid>> {
    db.query_row("SELECT id FROM runners WHERE singleton=1", [], |row| {
        row.get::<_, String>(0)
    })
    .optional()?
    .as_deref()
    .map(parse_id)
    .transpose()
}

pub(super) fn run_runner(db: &Connection, run: &str) -> Result<Uuid> {
    parse_id(
        &db.query_row("SELECT runner FROM runs WHERE id=?", [run], |row| {
            row.get::<_, String>(0)
        })?,
    )
}

pub(super) fn authorize(db: &Connection, keys: &Keys, bearer: &str) -> Result<Uuid> {
    let row = db
        .query_row(
            "SELECT id,verifier FROM runners WHERE singleton=1",
            [],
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
    let verifier = keys.runner_verifier(id, bearer);
    db.execute(
        "INSERT INTO runners(singleton,id,name,owner,seed_id,verifier) VALUES(1,?,?,'user',?,?)",
        params![id.to_string(), name, keys.fingerprint(), verifier.as_ref()],
    )?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn fixture(db: &Connection, keys: &Keys, bearer: &str) -> Result<()> {
    if id(db)?.is_none() {
        insert(db, keys, parse_id(RUNNER_ID)?, "runner", bearer)?;
    }
    Ok(())
}

pub(crate) fn verify(db: &Connection) -> anyhow::Result<()> {
    let current = db
        .query_row(
            "SELECT id,name,seed_id,owner FROM runners WHERE singleton=1",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?;
    if let Some((id, name, seed, owner)) = current {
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

impl Store {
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
        if let Some(id) = id(&tx)? {
            let name: String = tx.query_row(
                "SELECT name FROM runners WHERE id=?",
                [id.to_string()],
                |r| r.get(0),
            )?;
            if name != request.name
                || !authorize(&tx, &self.keys, &request.bearer).is_ok_and(|owner| owner == id)
            {
                return Err(Error::Conflict("a runner is already registered"));
            }
            return Ok(Registered { id, name });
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
