//! Persistent pickup setting for the instance's one owned runner.
use super::*;
use crate::runner_pickup::{Pickup, SetPickup};
use rusqlite::TransactionBehavior;

fn read(db: &Connection, runner: Uuid) -> Result<Pickup> {
    db.query_row(
        "SELECT paused,revision FROM runners WHERE id=?",
        [runner.to_string()],
        |r| {
            Ok(Pickup {
                paused: r.get(0)?,
                revision: r.get(1)?,
            })
        },
    )
    .optional()?
    .ok_or(Error::Missing)
}

pub(super) fn paused(db: &Connection, runner: Uuid) -> Result<bool> {
    Ok(read(db, runner)?.paused)
}

pub(super) fn allow_pickup(db: &Connection, runner: Uuid) -> Result<()> {
    if paused(db, runner)? {
        return Err(Error::Conflict("runner pickup is paused"));
    }
    Ok(())
}

impl Store {
    pub(crate) fn runner_pickup(&self, key: &str) -> Result<Pickup> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        let runner = runner_registry::id(&self.db)?.ok_or(Error::Missing)?;
        read(&self.db, runner)
    }

    pub(crate) fn set_runner_pickup(
        &mut self,
        key: &str,
        body: SetPickup,
    ) -> Result<(Pickup, bool)> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        if body.base_revision < 1 {
            return Err(Error::Invalid("expected a positive runner pickup revision"));
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let runner = runner_registry::id(&tx)?.ok_or(Error::Missing)?;
        let current = read(&tx, runner)?;
        let next = body.base_revision.checked_add(1);
        // Like project pickup, a no-op or the exact one-flip replay succeeds.
        if current.paused == body.paused
            && (current.revision == body.base_revision || Some(current.revision) == next)
        {
            return Ok((current, false));
        }
        if current.revision != body.base_revision {
            return Err(Error::Conflict(
                "stale runner pickup revision; inspect the runner again",
            ));
        }
        let next = next.ok_or(Error::Conflict("runner pickup revision exhausted"))?;
        tx.execute(
            "UPDATE runners SET paused=?,revision=? WHERE id=?",
            params![body.paused, next, runner.to_string()],
        )?;
        tx.commit()?;
        Ok((
            Pickup {
                paused: body.paused,
                revision: next,
            },
            true,
        ))
    }
}
