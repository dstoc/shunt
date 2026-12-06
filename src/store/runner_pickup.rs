//! Persistent pickup setting for the instance's one owned runner.
use super::*;
use crate::runner_pickup::{Pickup, SetPickup};
use rusqlite::TransactionBehavior;

fn read(db: &Connection) -> Result<Pickup> {
    Ok(db.query_row(
        "SELECT paused,revision FROM runner_pickup WHERE singleton=1",
        [],
        |r| {
            Ok(Pickup {
                paused: r.get(0)?,
                revision: r.get(1)?,
            })
        },
    )?)
}

pub(super) fn paused(db: &Connection) -> Result<bool> {
    Ok(read(db)?.paused)
}

pub(super) fn allow_pickup(db: &Connection) -> Result<()> {
    if paused(db)? {
        return Err(Error::Conflict("runner pickup is paused"));
    }
    Ok(())
}

pub(crate) fn verify(db: &Connection) -> anyhow::Result<()> {
    let setting = read(db)?;
    anyhow::ensure!(
        setting.revision > 0 && setting.paused == (setting.revision % 2 == 0),
        "invalid runner pickup setting"
    );
    Ok(())
}

impl Store {
    pub(crate) fn runner_pickup(&self, key: &str) -> Result<Pickup> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        read(&self.db)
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
        let current = read(&tx)?;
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
            "UPDATE runner_pickup SET paused=?,revision=? WHERE singleton=1",
            params![body.paused, next],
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
