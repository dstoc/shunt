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
    anyhow::ensure!(
        existing == 0 || existing == definition.states().count(),
        "workflow revision already has a different definition"
    );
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
    let requested = definition.review.as_ref().map(|r| {
        (
            r.state.as_str(),
            r.evidence.name.as_str(),
            r.evidence.kind.as_str(),
        )
    });
    if existing == 0 {
        if let Some((state, name, kind)) = requested {
            tx.execute(
                "INSERT INTO review_requirements VALUES(?,?,?,?)",
                params![definition.revision, state, name, kind],
            )?;
        }
    } else {
        let stored: Option<(String, String, String)> = tx
            .query_row(
                "SELECT state,name,kind FROM review_requirements WHERE revision=?",
                [definition.revision],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        anyhow::ensure!(
            stored.as_ref().map(|(state, name, kind)| (
                state.as_str(),
                name.as_str(),
                kind.as_str()
            )) == requested,
            "workflow revision already has a different definition"
        );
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
        AND NOT EXISTS(SELECT revision FROM workflow_states WHERE revision>2 GROUP BY revision
            HAVING sum(kind='external_wait')<>1 OR sum(kind='work')<>1 OR sum(kind='terminal')<>1)
",[],|r|r.get(0))?;
    anyhow::ensure!(valid, "incomplete workflow definition");
    if db.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))? < 14 {
        return Ok(());
    }
    let review_consistent: bool = db.query_row(
        "SELECT NOT EXISTS(
            SELECT 1 FROM workflow_states s LEFT JOIN review_requirements r
              ON (r.revision,r.state)=(s.revision,s.id)
            WHERE s.kind='review' AND r.revision IS NULL
         ) AND NOT EXISTS(
            SELECT 1 FROM review_requirements r LEFT JOIN workflow_states s
              ON (s.revision,s.id)=(r.revision,r.state)
            WHERE s.kind IS NOT 'review'
         ) AND NOT EXISTS(
            SELECT 1 FROM review_submissions s
            JOIN review_requirements r ON r.revision=s.revision
            JOIN review_artifact_versions v ON (v.issue,v.kind,v.id)=(s.issue,s.kind,s.artifact_version)
            WHERE v.name<>r.name
         )",
        [], |r| r.get(0)
    )?;
    anyhow::ensure!(review_consistent, "invalid Review evidence references");
    Ok(())
}
