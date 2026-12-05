use super::*;
use crate::restore::ActivationConflict;

#[derive(serde::Serialize, ts_rs::TS)]
pub(crate) struct RestoreStatus {
    pub(crate) restore_id: Option<String>,
}

pub(crate) fn identity(db: &Connection) -> rusqlite::Result<Option<String>> {
    db.query_row(
        "SELECT restore_id FROM restore_control WHERE singleton=1",
        [],
        |r| r.get(0),
    )
}

// Check the persisted hold before admitting, launching, or completing work.
pub(crate) fn allow_work(db: &Connection) -> Result<()> {
    if identity(db)?.is_some() {
        return Err(Error::Conflict("dispatch held after restore"));
    }
    Ok(())
}

impl Store {
    pub(crate) fn restore_status(&self, user: &str) -> Result<RestoreStatus> {
        if !self.keys.user(user) {
            return Err(Error::Unauthorized);
        }
        Ok(RestoreStatus {
            restore_id: identity(&self.db)?,
        })
    }

    pub(crate) fn activate_restored(
        &mut self,
        user: &str,
        id: Uuid,
        original_fenced: bool,
    ) -> Result<RestoreStatus> {
        if !self.keys.user(user) {
            return Err(Error::Unauthorized);
        }
        if !original_fenced {
            return Err(Error::Invalid("confirm original deployment fenced"));
        }
        let tx = self.db.transaction()?;
        if identity(&tx)? != Some(id.to_string()) {
            return Err(Error::Conflict(
                ActivationConflict::StaleIdentity.response_text(),
            ));
        }
        let unresolved: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM runs WHERE (finish IS NULL AND recovery IS NULL) OR stop_pending=1)", [], |r| r.get(0))?;
        if unresolved {
            return Err(Error::Conflict(
                ActivationConflict::UnresolvedWork.response_text(),
            ));
        }
        tx.execute(
            "UPDATE restore_control SET restore_id=NULL WHERE singleton=1",
            [],
        )?;
        tx.commit()?;
        Ok(RestoreStatus { restore_id: None })
    }
}
