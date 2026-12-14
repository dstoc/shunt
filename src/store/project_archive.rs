//! Pause-first archive controls.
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
    pub(crate) fn set_project_archived(
        &mut self,
        key: &str,
        project: Option<&str>,
        base_revision: i64,
        value: bool,
    ) -> Result<(crate::project_pause::ProjectView, bool)> {
        let (project, actor) = self.work_project(key, project)?;
        let pickup_supported = self.project_supports_pickup(project);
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
        let mut control = project_pause::read(&tx, project, pickup_supported)?;
        if control.archive_revision != base_revision {
            let replay: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM activity WHERE project_id=?
                 AND project_archive_revision=? AND kind=?)",
                params![project, next, kind],
                |r| r.get(0),
            )?;
            return if replay {
                Ok((control, false))
            } else {
                Err(Error::Conflict("stale project archive revision"))
            };
        }
        if control.archived == value {
            return Ok((control, false));
        }
        restore::allow_work(&tx)?;
        if value {
            if !control.paused {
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
            "INSERT INTO activity(kind,actor,project_id,project_archive_revision) VALUES(?,?,?,?)",
            params![kind, actor.id(), project, next],
        )?;
        if !value {
            blockers::refresh_unarchived(&tx, project, tx.last_insert_rowid())?;
        }
        tx.commit()?;
        control.archived = value;
        control.archive_revision = next;
        Ok((control, true))
    }
}

pub(crate) fn verify(db: &Connection) -> anyhow::Result<()> {
    use agents::{INVALID_LIFECYCLE, LIFECYCLE_EVIDENCE};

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
    let history_error: Option<String> = db.query_row(
        &format!("WITH archives AS MATERIALIZED (
            SELECT a.project_id,a.sequence,ending.sequence AS unarchived
            FROM activity a LEFT JOIN activity ending
              ON ending.project_id=a.project_id AND ending.kind='project_unarchived'
              AND ending.project_archive_revision=a.project_archive_revision+1
            WHERE a.project_archive_revision IS NOT NULL AND a.kind='project_archived'
         ), lifecycle_runs AS MATERIALIZED (
            SELECT r.id,r.agent_project,r.runner,r.execution_id,r.agent_activity_cutoff,
                   r.settlement_sequence,r.settlement_timestamp,r.stop_pending,
                   r.finish IS NOT NULL AS finished,r.recovery
            FROM runs r WHERE r.issue_id IS NULL AND r.agent_project IN (SELECT project_id FROM archives)
         ), evidence AS MATERIALIZED ({LIFECYCLE_EVIDENCE})
         SELECT CASE
           WHEN EXISTS (
             SELECT 1 FROM agent_routes r JOIN issues i ON i.id=r.issue_id
             JOIN projects p ON p.id=i.project_id WHERE p.archived
           ) THEN 'archived project retains a route decision'
           WHEN EXISTS (
             SELECT 1 FROM lifecycle_runs r LEFT JOIN evidence e ON e.run_id=r.id
             WHERE e.registrations IS NOT 1 OR e.registered IS NULL
           ) THEN 'inconsistent run registration for project with archive history'
           WHEN EXISTS (
             SELECT 1 FROM lifecycle_runs r JOIN evidence e ON e.run_id=r.id
             LEFT JOIN activity terminal ON terminal.sequence=r.settlement_sequence
             WHERE {INVALID_LIFECYCLE}
           ) THEN 'inconsistent run lifecycle for project with archive history'
           WHEN EXISTS (
             SELECT 1 FROM archives a JOIN issues i ON i.project_id=a.project_id
             JOIN activity_related r ON r.issue_id=i.id
             WHERE r.kind IN ('blocking_relations_added','blocking_relations_removed','parent_changed',
                              'blocker_completed','blocker_reopened','blocker_resolution_changed')
               AND r.sequence>a.sequence AND (a.unarchived IS NULL OR r.sequence<a.unarchived)
           ) OR EXISTS (
             SELECT 1 FROM archives a JOIN issues i ON i.project_id=a.project_id
             JOIN activity edit ON edit.issue_id=i.id
             WHERE edit.kind IN ('blocking_relations_added','blocking_relations_removed','parent_changed')
               AND edit.sequence>a.sequence AND (a.unarchived IS NULL OR edit.sequence<a.unarchived)
           ) THEN 'blocker activity changed an archived issue'
           WHEN EXISTS (
             SELECT 1 FROM activity_related r JOIN activity a ON a.sequence=r.sequence
             JOIN issues i ON i.id=r.issue_id
             WHERE (r.kind='project_unarchived' OR a.kind='project_unarchived')
               AND (r.kind IS NOT 'project_unarchived' OR a.kind IS NOT 'project_unarchived'
                    OR a.project_id IS NOT i.project_id OR r.run_id IS NOT NULL)
           ) THEN 'inconsistent issue projection on project unarchive'
           WHEN EXISTS (
             SELECT 1 FROM archives a JOIN activity pickup ON pickup.project_id=a.project_id
             WHERE pickup.kind='project_pickup_resumed' AND pickup.project_pickup_revision IS NOT NULL
               AND pickup.sequence>a.sequence AND (a.unarchived IS NULL OR pickup.sequence<a.unarchived)
           ) THEN 'project pickup resumed while archived'
           WHEN EXISTS (
             SELECT 1 FROM archives a JOIN lifecycle_runs r ON r.agent_project=a.project_id
             JOIN evidence e ON e.run_id=r.id
             WHERE e.registered>a.sequence
               AND (a.unarchived IS NULL OR e.registered<a.unarchived)
           ) THEN 'project had a run registered while archived'
           WHEN EXISTS (
             SELECT 1 FROM archives a JOIN lifecycle_runs r ON r.agent_project=a.project_id
             JOIN evidence e ON e.run_id=r.id
             WHERE e.registered<a.sequence
               AND (r.settlement_sequence IS NULL OR r.settlement_sequence>=a.sequence
                 OR (r.execution_id IS NOT NULL AND (e.stopped IS NULL OR e.stopped>=a.sequence)))
           ) THEN 'project was archived before its runs were quiescent'
         END"),
        [],
        |r| r.get(0),
    )?;
    if let Some(error) = history_error {
        anyhow::bail!(error);
    }
    Ok(())
}
