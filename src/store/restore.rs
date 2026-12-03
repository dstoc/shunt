use super::*;

pub(crate) fn identity(db: &Connection) -> rusqlite::Result<Option<String>> {
    db.query_row(
        "SELECT restore_id FROM restore_control WHERE singleton=1",
        [],
        |r| r.get(0),
    )
}

// Admission and launch both check the persisted hold before authorizing execution.
pub(crate) fn allow_work(db: &Connection) -> Result<()> {
    if identity(db)?.is_some() {
        return Err(Error::Conflict("dispatch held after restore"));
    }
    Ok(())
}

impl Store {
    pub fn restore_status(&self, user: &str) -> Result<Value> {
        if !self.keys.user(user) {
            return Err(Error::Unauthorized);
        }
        Ok(json!({"restore_id": identity(&self.db)?}))
    }

    pub fn activate_restored(
        &mut self,
        user: &str,
        id: Uuid,
        original_fenced: bool,
    ) -> Result<Value> {
        if !self.keys.user(user) {
            return Err(Error::Unauthorized);
        }
        if !original_fenced {
            return Err(Error::Invalid("confirm original deployment fenced"));
        }
        let tx = self.db.transaction()?;
        if identity(&tx)? != Some(id.to_string()) {
            return Err(Error::Conflict("stale restore identity"));
        }
        let unresolved: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM runs WHERE (finish IS NULL AND recovery IS NULL) OR stop_pending=1)", [], |r| r.get(0))?;
        if unresolved {
            return Err(Error::Conflict(
                "restore has unresolved reservations or stop holds",
            ));
        }
        tx.execute(
            "UPDATE restore_control SET restore_id=NULL WHERE singleton=1",
            [],
        )?;
        schedules::anchor(&tx, schedules::utc_minute()?)?;
        tx.commit()?;
        Ok(json!({"restore_id": null}))
    }
}
