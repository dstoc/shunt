//! Persistent pickup settings for owned runners.
use super::*;
use crate::runner_pickup::{Pickup, PickupStatus, SetPickup};
use rusqlite::TransactionBehavior;

fn read(db: &Connection, runner: Uuid) -> Result<Pickup> {
    let query = if crate::deployment::attached(db)? {
        "SELECT paused,revision FROM registry.deployment_runners WHERE id=?"
    } else {
        "SELECT paused,revision FROM runners WHERE id=?"
    };
    db.query_row(query, [runner.to_string()], |r| {
        Ok(Pickup {
            paused: r.get(0)?,
            revision: r.get(1)?,
        })
    })
    .optional()?
    .ok_or(Error::Missing)
}

pub(super) fn paused(db: &Connection, runner: Uuid) -> Result<bool> {
    Ok(read(db, runner)?.paused)
}

pub(super) fn allow_pickup(db: &Connection, runner: Uuid) -> Result<()> {
    runner_registry::active_user(db, runner)?;
    if paused(db, runner)? {
        return Err(Error::Conflict("runner pickup is paused"));
    }
    Ok(())
}

impl Store {
    pub(crate) fn runner_pickup(&self, key: &str, runner: Uuid) -> Result<PickupStatus> {
        let tx = self.db.unchecked_transaction()?;
        let owner = execution_access::direct_principal(&tx, &self.keys, key)?;
        runner_registry::ensure_owned(&tx, runner, owner.id())?;
        let pickup = read(&tx, runner)?;
        Ok(pickup.with_backoff(runner_backoff::active_until(
            &tx,
            runner,
            self.runner_backoff_now(),
        )?))
    }

    pub(crate) fn set_runner_pickup(
        &mut self,
        key: &str,
        runner: Uuid,
        body: SetPickup,
    ) -> Result<(Pickup, bool)> {
        if body.base_revision < 1 {
            return Err(Error::Invalid("expected a positive runner pickup revision"));
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let owner = execution_access::direct_principal(&tx, &self.keys, key)?;
        runner_registry::ensure_owned(&tx, runner, owner.id())?;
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
        let event = if body.paused {
            runner_activity::Kind::PickupPaused
        } else {
            runner_activity::Kind::PickupResumed
        };
        runner_activity::record(&tx, runner, (self.clock)(), event)?;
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
