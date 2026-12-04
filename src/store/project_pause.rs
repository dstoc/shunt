//! Persist only project pickup intent. Runner ownership and restore have their own controls.
use super::*;
use crate::project_pause::{Pickup, SetPickup};
use rusqlite::TransactionBehavior;

fn read(db: &Connection) -> Result<Pickup> {
    Ok(db.query_row(
        "SELECT id,default_workflow_id,pickup_paused,pickup_revision
         FROM configured_project JOIN projects USING(id) WHERE id=?",
        [agent_work::PROJECT],
        |row| {
            Ok(Pickup {
                project_id: row.get(0)?,
                default_workflow_id: row.get(1)?,
                paused: row.get(2)?,
                revision: row.get(3)?,
            })
        },
    )?)
}

pub(super) fn paused(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT pickup_paused FROM configured_project WHERE id=?",
        [agent_work::PROJECT],
        |row| row.get(0),
    )?)
}

pub(super) fn allow_pickup(db: &Connection) -> Result<()> {
    if paused(db)? {
        return Err(Error::Conflict("project agent pickup is paused"));
    }
    Ok(())
}

impl Store {
    pub(crate) fn project_pickup(&self, key: &str) -> Result<Pickup> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        read(&self.db)
    }

    pub(crate) fn set_project_pickup(
        &mut self,
        key: &str,
        body: SetPickup,
    ) -> Result<(Pickup, bool)> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        if body.base_revision < 1 {
            return Err(Error::Invalid("expected a positive pickup revision"));
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut control = read(&tx)?;
        let next = body.base_revision.checked_add(1);
        // The revision only advances when the flag flips. Its immediate
        // successor with the requested value is the exact achieved change.
        if control.paused == body.paused
            && (control.revision == body.base_revision || Some(control.revision) == next)
        {
            return Ok((control, false));
        }
        if control.revision != body.base_revision {
            return Err(Error::Conflict(
                "stale pickup revision; inspect the project again",
            ));
        }
        let next = next.ok_or(Error::Conflict("pickup revision exhausted"))?;
        tx.execute(
            "UPDATE configured_project SET pickup_paused=?,pickup_revision=? WHERE id=?",
            params![body.paused, next, control.project_id],
        )?;
        let kind = if body.paused {
            "project_pickup_paused"
        } else {
            "project_pickup_resumed"
        };
        tx.execute(
            "INSERT INTO activity(kind,actor,project_id,project_pickup_revision) VALUES(?,'user',?,?)",
            params![kind, control.project_id, next],
        )?;
        tx.commit()?;
        control.revision = next;
        control.paused = body.paused;
        Ok((control, true))
    }
}

pub(crate) fn verify(db: &Connection) -> anyhow::Result<()> {
    let consistent: bool = db.query_row(
        "SELECT p.pickup_revision-1=count(a.sequence)
            AND p.pickup_revision=coalesce(max(a.project_pickup_revision),1)
            AND p.pickup_paused=(p.pickup_revision%2=0)
            AND count(*) FILTER (
                WHERE a.kind IS NOT CASE a.project_pickup_revision%2
                      WHEN 0 THEN 'project_pickup_paused' ELSE 'project_pickup_resumed' END
                AND a.sequence IS NOT NULL)=0
            AND count(*) FILTER (WHERE predecessor.sequence>=a.sequence)=0
         FROM configured_project p LEFT JOIN activity a ON a.project_id=p.id
         LEFT JOIN activity predecessor ON predecessor.project_id=a.project_id
            AND predecessor.project_pickup_revision=a.project_pickup_revision-1
         WHERE p.id=? GROUP BY p.id",
        [agent_work::PROJECT],
        |row| row.get(0),
    )?;
    anyhow::ensure!(consistent, "inconsistent project pickup history");
    Ok(())
}
