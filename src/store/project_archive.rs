//! Pause-first archive controls. The prototype has no transport entry point.
use super::*;
use rusqlite::TransactionBehavior;

const LIVE_CLAIM: &str = "EXISTS(SELECT 1 FROM issues i JOIN claims c
    ON c.issue_id=i.id AND c.outcome IS NULL WHERE i.project_id=p.id)";
const UNQUIESCED_RUN: &str = "((r.finish IS NULL AND r.recovery IS NULL) OR r.stop_pending=1)";
const RUN_PROJECT: &str =
    "coalesce(r.agent_project, (SELECT i.project_id FROM issues i WHERE i.id=r.issue_id))";
const READ_ONLY: Error = Error::Conflict("project is archived");

pub(super) fn archived(db: &Connection, project: &str) -> Result<bool> {
    Ok(
        db.query_row("SELECT archived FROM projects WHERE id=?", [project], |r| {
            r.get(0)
        })?,
    )
}

pub(super) fn allow_write(db: &Connection, project: &str) -> Result<()> {
    if archived(db, project)? {
        return Err(READ_ONLY);
    }
    Ok(())
}

pub(super) fn allow_issue_write(db: &Connection, issue: &str) -> Result<()> {
    let sealed: bool = db
        .query_row(
            "SELECT p.archived FROM issues i JOIN projects p ON p.id=i.project_id WHERE i.id=?",
            [issue],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(Error::Missing)?;
    if sealed {
        return Err(READ_ONLY);
    }
    Ok(())
}

impl Store {
    #[allow(dead_code)] // Exercise the real transaction without exposing a public command.
    pub(super) fn set_project_archived(
        &mut self,
        key: &str,
        project: &str,
        base_revision: i64,
        value: bool,
    ) -> Result<()> {
        let project = self.owner_registry_project(key, project)?;
        if base_revision < 1 {
            return Err(Error::Invalid("expected a positive archive revision"));
        }
        let next = base_revision
            .checked_add(1)
            .ok_or(Error::Conflict("archive revision exhausted"))?;
        let kind = if value {
            "project_archived"
        } else {
            "project_unarchived"
        };
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (current, actual, paused): (i64, bool, bool) = tx.query_row(
            "SELECT archive_revision,archived,pickup_paused FROM projects WHERE id=?",
            [project],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        if current != base_revision {
            let replay: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM activity WHERE project_id=?
                 AND project_archive_revision=? AND kind=?)",
                params![project, next, kind],
                |r| r.get(0),
            )?;
            return if replay {
                Ok(())
            } else {
                Err(Error::Conflict("stale project archive revision"))
            };
        }
        if actual == value {
            return Ok(());
        }
        restore::allow_work(&tx)?;
        if value {
            if !paused {
                return Err(Error::Conflict("pause project pickup before archiving"));
            }
            let claim: bool = tx.query_row(
                &format!("SELECT {LIVE_CLAIM} FROM projects p WHERE p.id=?"),
                [project],
                |r| r.get(0),
            )?;
            if claim {
                return Err(Error::Conflict("project has a live claim"));
            }
            let run_hold: Option<String> = tx
                .query_row(
                    &format!(
                        "SELECT CASE WHEN execution_id IS NULL THEN 'pending reservation'
                    WHEN finish IS NULL AND recovery IS NULL THEN 'running agent'
                    ELSE 'verified stop pending' END FROM runs r
                    WHERE {RUN_PROJECT}=? AND {UNQUIESCED_RUN} ORDER BY id LIMIT 1"
                    ),
                    [project],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(reason) = run_hold.as_deref() {
                return Err(Error::Conflict(match reason {
                    "pending reservation" => "project has a pending reservation",
                    "running agent" => "project has a running agent",
                    _ => "project is awaiting verified stop",
                }));
            }
        }
        tx.execute(
            "UPDATE projects SET archived=?,archive_revision=? WHERE id=?",
            params![value, next, project],
        )?;
        tx.execute(
            "INSERT INTO activity(kind,actor,project_id,project_archive_revision) VALUES(?,'user',?,?)",
            params![kind,project,next],
        )?;
        tx.commit()?;
        Ok(())
    }
}

pub(crate) fn verify(db: &Connection) -> anyhow::Result<()> {
    let valid: bool = db.query_row(&format!(
        "SELECT NOT EXISTS(
           SELECT 1 FROM projects p WHERE
           (p.archived AND (NOT p.pickup_paused OR {LIVE_CLAIM}
              OR EXISTS(SELECT 1 FROM runs r WHERE {RUN_PROJECT}=p.id AND {UNQUIESCED_RUN})))
           OR p.archived<>(p.archive_revision%2=0)
           OR p.archive_revision-1<>(SELECT count(*) FROM activity a WHERE a.project_id=p.id
                 AND a.project_archive_revision BETWEEN 2 AND p.archive_revision)
         ) AND NOT EXISTS(
           SELECT 1 FROM activity a JOIN projects p ON p.id=a.project_id
           WHERE a.project_archive_revision IS NOT NULL
             AND (a.project_archive_revision>p.archive_revision OR NOT a.valid_subject
                 OR (a.kind='project_archived')<>(a.project_archive_revision%2=0)
                 OR (a.project_archive_revision>2 AND a.sequence <=
                      (SELECT earlier.sequence FROM activity earlier WHERE earlier.project_id=a.project_id
                       AND earlier.project_archive_revision=a.project_archive_revision-1))
                 OR (SELECT pickup.kind FROM activity pickup WHERE pickup.project_id=a.project_id
                     AND pickup.project_pickup_revision IS NOT NULL AND pickup.sequence<a.sequence
                     ORDER BY pickup.project_pickup_revision DESC LIMIT 1) IS NOT 'project_pickup_paused')
         )"), [], |r| r.get(0),
    )?;
    anyhow::ensure!(valid, "inconsistent project archive history or quiescence");
    let history: bool = db.query_row(
        "WITH archives AS MATERIALIZED (
            SELECT project_id,sequence FROM activity
            WHERE project_archive_revision IS NOT NULL AND kind='project_archived'
         ), ownership AS (
            SELECT r.id,r.agent_project,r.settlement_sequence,r.execution_id,
                min(a.sequence) FILTER (WHERE a.kind='agent_registered') AS registered,
                min(a.sequence) FILTER (WHERE a.kind='local_stop_verified'
                  AND a.sequence>r.settlement_sequence) AS stopped
            FROM runs r JOIN activity a ON a.run_id=r.id AND a.actor=r.runner
            WHERE r.issue_id IS NULL AND r.agent_project IN (SELECT project_id FROM archives)
               AND a.issue_id IS NULL AND a.claim_id IS NULL
               AND a.kind IN ('agent_registered','local_stop_verified')
            GROUP BY r.id
         )
         SELECT NOT EXISTS (
            SELECT 1 FROM archives a JOIN ownership r ON r.agent_project=a.project_id
            WHERE r.registered<a.sequence
              AND (r.settlement_sequence IS NULL OR r.settlement_sequence>=a.sequence
                OR (r.execution_id IS NOT NULL AND (r.stopped IS NULL OR r.stopped>=a.sequence)))
         )",
        [],
        |r| r.get(0),
    )?;
    anyhow::ensure!(
        history,
        "project was archived before its runs were quiescent"
    );
    Ok(())
}
