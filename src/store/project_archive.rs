//! Private project lifecycle. Public project controls do not expose it yet.
use super::*;
use rusqlite::TransactionBehavior;

const LIVE_CLAIM: &str = "EXISTS (
    SELECT 1 FROM issues i JOIN claims c ON c.issue_id=i.id AND c.outcome IS NULL
    WHERE i.project_id=p.id
)";

fn record(
    tx: &Transaction<'_>,
    project: &str,
    revision: i64,
    kind: &str,
    actor: &str,
) -> Result<()> {
    tx.execute(
        "INSERT INTO activity(kind,actor,project_id,project_archive_revision)
         VALUES(?,?,?,?)",
        params![kind, actor, project, revision],
    )?;
    Ok(())
}

impl Store {
    // Keep owner authority testable without exposing an incomplete archive policy.
    #[allow(dead_code)]
    pub(super) fn set_project_archived(
        &mut self,
        key: &str,
        project: &str,
        base_revision: i64,
        archived: bool,
    ) -> Result<()> {
        let project = self.owner_registry_project(key, project)?;
        if base_revision < 1 {
            return Err(Error::Invalid("expected a positive archive revision"));
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (phase, revision, live): (String, i64, bool) = tx.query_row(
            &format!("SELECT p.archive_state,p.archive_revision,{LIVE_CLAIM} FROM projects p WHERE p.id=?"),
            [project],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let achieved = archived == (phase != "open");
        let next = base_revision.checked_add(1);
        let completed_drain = archived
            && phase == "archived"
            && base_revision.checked_add(2) == Some(revision)
            && tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM activity WHERE project_id=?
                 AND project_archive_revision=? AND kind='project_archived' AND actor='server')",
                params![project, revision],
                |r| r.get::<_, bool>(0),
            )?;
        if achieved && (base_revision == revision || next == Some(revision) || completed_drain) {
            return Ok(());
        }
        if base_revision != revision {
            return Err(Error::Conflict("stale project archive revision"));
        }
        restore::allow_work(&tx)?;
        let (phase, kind) = match (archived, phase.as_str(), live) {
            (true, "open", true) => ("draining", "project_draining"),
            (true, "open", false) => ("archived", "project_archived"),
            (false, "archived", _) => ("open", "project_unarchived"),
            _ => return Err(Error::Conflict("project is still draining")),
        };
        let next = next.ok_or(Error::Conflict("project archive revision exhausted"))?;
        tx.execute(
            "UPDATE projects SET archive_state=?,archive_revision=? WHERE id=?",
            params![phase, next, project],
        )?;
        record(&tx, project, next, kind, "user")?;
        tx.commit()?;
        Ok(())
    }
}

/// Called after the claim's own outcome and activity have been written.
pub(super) fn after_claim_close(tx: &Transaction<'_>, claim: &str) -> Result<()> {
    let changed: Option<(String, i64)> = tx
        .query_row(
            &format!(
                "UPDATE projects AS p SET archive_state='archived',archive_revision=archive_revision+1
                 WHERE p.id=(SELECT i.project_id FROM claims c JOIN issues i ON i.id=c.issue_id
                             WHERE c.id=? AND c.outcome IS NOT NULL)
                   AND p.archive_state='draining' AND NOT {LIVE_CLAIM}
                 RETURNING id,archive_revision"
            ),
            [claim],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((project, revision)) = changed {
        record(tx, &project, revision, "project_archived", "server")?;
    }
    Ok(())
}

pub(crate) fn verify_history(db: &Connection) -> anyhow::Result<()> {
    let consistent: bool = db.query_row(
        &format!(
            "SELECT NOT EXISTS (
                SELECT 1 FROM projects p
                LEFT JOIN activity a ON a.project_id=p.id AND a.project_archive_revision IS NOT NULL
                LEFT JOIN activity previous ON previous.project_id=p.id
                    AND previous.project_archive_revision=a.project_archive_revision-1
                LEFT JOIN activity created ON created.project_id=p.id
                    AND created.project_default_workflow_revision=1 AND created.kind='project_created'
                GROUP BY p.id
                HAVING p.archive_revision-1<>count(a.sequence)
                   OR p.archive_revision IS NOT coalesce(max(a.project_archive_revision),1)
                   OR p.archive_state IS NOT coalesce(max(CASE WHEN a.project_archive_revision=p.archive_revision THEN
                       CASE a.kind WHEN 'project_draining' THEN 'draining'
                                   WHEN 'project_archived' THEN 'archived'
                                   WHEN 'project_unarchived' THEN 'open' END END),'open')
                   OR (p.archive_state<>'open' AND (p.archive_state='draining') IS NOT {LIVE_CLAIM})
                   OR count(*) FILTER (WHERE a.sequence IS NOT NULL AND (
                       NOT a.valid_subject OR created.sequence IS NULL OR a.sequence<=created.sequence
                       OR (a.project_archive_revision>2 AND
                           (previous.sequence IS NULL OR a.sequence<=previous.sequence))
                       OR (CASE
                           WHEN a.kind='project_unarchived' THEN previous.kind='project_archived'
                           WHEN a.kind='project_archived' AND a.actor='server' THEN previous.kind='project_draining'
                           ELSE previous.kind='project_unarchived' OR a.project_archive_revision=2
                       END) IS NOT TRUE
                   ))<>0
            )"
        ),
        [],
        |r| r.get(0),
    )?;
    anyhow::ensure!(consistent, "inconsistent project archive history");
    Ok(())
}
