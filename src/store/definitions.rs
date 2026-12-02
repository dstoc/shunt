//! Import an immutable revision. Actions have fixed roles and state kinds.
use super::*;
use shunt::workflow::Definition;

pub(super) fn install(tx: &Transaction, definition: &Definition) -> anyhow::Result<()> {
    definition.validate()?;
    let existing: usize = tx.query_row(
        "SELECT count(*) FROM workflow_states WHERE revision=?",
        [definition.revision],
        |r| r.get(0),
    )?;
    for (kind, id) in definition.states() {
        if existing == 0 {
            tx.execute(
                "INSERT INTO workflow_states(revision,id,kind) VALUES(?,?,?)",
                params![definition.revision, id, kind],
            )?;
        } else {
            let matches: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM workflow_states WHERE revision=? AND id=? AND kind=?)",
                params![definition.revision, id, kind],
                |r| r.get(0),
            )?;
            anyhow::ensure!(
                matches,
                "workflow revision already has a different definition"
            );
        }
    }
    Ok(())
}

/// An empty database still needs the built-in revision. Partial definitions
/// would otherwise pass foreign-key checks until their missing state is used.
pub(crate) fn verify(db: &Connection) -> anyhow::Result<()> {
    let valid:bool = db.query_row("SELECT
        (SELECT count(*) FROM workflow_states WHERE revision=2)=2
        AND EXISTS(SELECT 1 FROM workflow_states WHERE revision=2 AND id='implement' AND kind='work')
        AND EXISTS(SELECT 1 FROM workflow_states WHERE revision=2 AND id='done' AND kind='terminal')
        AND NOT EXISTS(SELECT revision FROM workflow_states WHERE revision>2 GROUP BY revision HAVING count(*)<>3)",
        [], |r|r.get(0))?;
    anyhow::ensure!(valid, "incomplete workflow definition");
    Ok(())
}
