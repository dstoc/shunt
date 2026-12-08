//! A reported cooldown is scheduling state, never a capacity charge or a claim revocation.
use super::*;
use rusqlite::Transaction;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy)]
pub(crate) struct Clock {
    started: Instant,
    epoch: i64,
}

impl Clock {
    pub(crate) fn anchored(observed: i64) -> Result<Self> {
        let started = Instant::now();
        let wall = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Error::InvalidActivity)?
            .as_secs() as i64;
        Ok(Self {
            started,
            epoch: wall.max(observed),
        })
    }

    pub(crate) fn now(self) -> i64 {
        self.epoch
            .saturating_add(self.started.elapsed().as_secs() as i64)
    }
}

impl Store {
    pub(crate) fn set_deployment_backoff_clock(&mut self, clock: Clock) {
        self.deployment_backoff_clock = Some(clock);
    }

    pub(super) fn runner_backoff_now(&self) -> i64 {
        self.deployment_backoff_clock
            .map_or_else(|| (self.clock)(), Clock::now)
    }
}

pub(super) fn advance_local(db: &Connection, now: i64) -> Result<bool> {
    db.execute(
        "UPDATE recovery_clock SET observed=?1 WHERE singleton=1 AND observed<?1
         AND EXISTS(SELECT 1 FROM runner_backoff)",
        [now],
    )?;
    Ok(db.execute(
        "DELETE FROM runner_backoff WHERE until <= max(?,
            (SELECT observed FROM recovery_clock WHERE singleton=1))",
        [now],
    )? != 0)
}

pub(super) fn record_local(
    db: &Connection,
    credential: runner_registry::Credential,
    now: i64,
    duration: u16,
) -> Result<()> {
    db.execute(
        "UPDATE recovery_clock SET observed=max(observed,?) WHERE singleton=1",
        [now],
    )?;
    db.execute(
        "INSERT INTO runner_backoff(runner,generation,reported_at,until)
         SELECT ?1,?2,observed,observed+?3 FROM recovery_clock WHERE singleton=1
         ON CONFLICT(runner) DO UPDATE SET generation=excluded.generation,
            reported_at=excluded.reported_at,until=excluded.until
         WHERE runner_backoff.generation!=excluded.generation OR runner_backoff.until<excluded.until",
        params![credential.runner.to_string(), credential.generation, duration],
    )?;
    Ok(())
}

pub(crate) fn record_registry(
    db: &Connection,
    credential: runner_registry::Credential,
    now: i64,
    duration: u16,
) -> Result<()> {
    db.execute(
        "UPDATE deployment_backoff_clock SET observed=max(observed,?) WHERE singleton=1",
        [now],
    )?;
    db.execute(
        "DELETE FROM deployment_runner_backoff
         WHERE until <= (SELECT observed FROM deployment_backoff_clock WHERE singleton=1)",
        [],
    )?;
    db.execute(
        "INSERT INTO deployment_runner_backoff(runner,generation,reported_at,until)
         SELECT ?1,?2,observed,observed+?3 FROM deployment_backoff_clock WHERE singleton=1
         ON CONFLICT(runner) DO UPDATE SET generation=excluded.generation,
            reported_at=excluded.reported_at,until=excluded.until
         WHERE deployment_runner_backoff.generation!=excluded.generation
            OR deployment_runner_backoff.until<excluded.until",
        params![
            credential.runner.to_string(),
            credential.generation,
            duration
        ],
    )?;
    Ok(())
}

pub(crate) fn registry_active_until(
    db: &Connection,
    runner: Uuid,
    now: i64,
    schema: &str,
) -> Result<Option<i64>> {
    Ok(db
        .query_row(
            &format!(
                "SELECT b.until FROM {schema}.deployment_runner_backoff b
                 JOIN {schema}.deployment_runner_credentials c USING(runner,generation)
                 CROSS JOIN {schema}.deployment_backoff_clock clock
                 WHERE b.runner=?1 AND c.retired=0 AND clock.singleton=1
                 AND b.until>max(?2,clock.observed)"
            ),
            params![runner.to_string(), now],
            |row| row.get(0),
        )
        .optional()?)
}

pub(super) fn active_until(db: &Connection, runner: Uuid, now: i64) -> Result<Option<i64>> {
    if crate::deployment::attached(db)? {
        return registry_active_until(db, runner, now, "registry");
    }
    Ok(db
        .query_row(
            "SELECT b.until FROM runner_backoff b
             JOIN runner_credentials c USING(runner,generation)
             CROSS JOIN recovery_clock clock
             WHERE b.runner=?1 AND c.retired=0 AND clock.singleton=1
             AND b.until>max(?2,clock.observed)",
            params![runner.to_string(), now],
            |row| row.get(0),
        )
        .optional()?)
}

pub(crate) fn active(db: &Connection, runner: Uuid, now: i64) -> Result<bool> {
    Ok(active_until(db, runner, now)?.is_some())
}

pub(super) fn allow_launch(db: &Connection, runner: Uuid, now: i64) -> Result<()> {
    if active(db, runner, now)? {
        return Err(Error::Conflict("runner is backing off"));
    }
    Ok(())
}

// A fresh launch can be the first observer of expiry when a stream isn't
// polling. Commit that observation with the launch using the same attached,
// rollback-journal transaction as the deployment capacity charge.
pub(crate) fn allow_fresh_launch(tx: &Transaction<'_>, runner: Uuid, now: i64) -> Result<()> {
    allow_launch(tx, runner, now)?;
    if crate::deployment::attached(tx)?
        && tx.execute(
            "DELETE FROM registry.deployment_runner_backoff
             WHERE runner=?1 AND until<=max(?2,
                (SELECT observed FROM registry.deployment_backoff_clock WHERE singleton=1))",
            params![runner.to_string(), now],
        )? != 0
    {
        tx.execute(
            "UPDATE registry.deployment_backoff_clock SET observed=max(observed,?) WHERE singleton=1",
            [now],
        )?;
    }
    Ok(())
}

pub(crate) fn verify_local(db: &Connection) -> anyhow::Result<()> {
    anyhow::ensure!(
        db.query_row(
            "SELECT NOT EXISTS(
                SELECT 1 FROM runner_backoff b JOIN runner_credentials c USING(runner,generation)
                CROSS JOIN recovery_clock clock WHERE c.retired!=0 OR b.reported_at>clock.observed
             ) AND NOT EXISTS(
                SELECT 1 FROM runner_backoff CROSS JOIN restore_control WHERE restore_id IS NOT NULL
             )",
            [],
            |row| row.get::<_, bool>(0),
        )?,
        "invalid runner cooldown"
    );
    Ok(())
}

pub(crate) fn verify_registry(db: &Connection) -> anyhow::Result<()> {
    anyhow::ensure!(
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM deployment_backoff_clock) AND NOT EXISTS(
                SELECT 1 FROM deployment_runner_backoff b
                JOIN deployment_runner_credentials c USING(runner,generation)
                CROSS JOIN deployment_backoff_clock clock
                WHERE c.retired!=0 OR b.reported_at>clock.observed
             )",
            [],
            |row| row.get::<_, bool>(0),
        )?,
        "invalid deployment runner cooldown"
    );
    Ok(())
}
