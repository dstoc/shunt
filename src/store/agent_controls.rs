//! Direct-owner controls for active agent runs and their claims.
use super::*;
use rusqlite::TransactionBehavior;

#[derive(serde::Serialize, ts_rs::TS)]
pub(crate) struct ActiveAgentRun {
    run_id: String,
    project_id: String,
    workflow: String,
    state: String,
    runner: String,
    model: String,
    effort: String,
    status: ActiveAgentStatus,
}

#[derive(serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
enum ActiveAgentStatus {
    Assigned,
    Running,
    StopPending,
}

impl Store {
    pub(crate) fn list_active_agents(&self, key: &str) -> Result<Vec<ActiveAgentRun>> {
        let principal = execution_access::direct_principal(&self.db, &self.keys, key)?;
        // Match the partial slot index, which bounds this read to all
        // occupied slots even when the runs table contains unbounded settled history.
        // An admitted execution already owes a stop report. Show the hold as its
        // status only after the run settles.
        let mut query = self.db.prepare(
            "SELECT id,agent_project,agent_workflow,agent_state,runner,
                    json_extract(launch,'$.model'),json_extract(launch,'$.effort'),
                    execution_id IS NOT NULL,
                    (finish IS NOT NULL OR recovery IS NOT NULL) AND stop_pending=1
             FROM runs INDEXED BY charged_runner_slots
             WHERE issue_id IS NULL
               AND ((finish IS NULL AND recovery IS NULL) OR stop_pending=1)
               AND runner IN (SELECT id FROM runners WHERE owner=?)
             ORDER BY runner,id",
        )?;
        let runs = query.query_map([principal.id()], |row| {
            let status = if row.get::<_, bool>(8)? {
                ActiveAgentStatus::StopPending
            } else if row.get::<_, bool>(7)? {
                ActiveAgentStatus::Running
            } else {
                ActiveAgentStatus::Assigned
            };
            Ok(ActiveAgentRun {
                run_id: row.get(0)?,
                project_id: row.get(1)?,
                workflow: row.get(2)?,
                state: row.get(3)?,
                runner: row.get(4)?,
                model: row.get(5)?,
                effort: row.get(6)?,
                status,
            })
        })?;
        Ok(runs.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub(crate) fn cancel_agent(&mut self, key: &str, run: Uuid) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let principal = execution_access::direct_principal(&tx, &self.keys, key)?;
        let id = run.to_string();
        let (recovery, finished): (Option<String>, bool) = tx
            .query_row(
                "SELECT recovery,finish IS NOT NULL FROM runs
                 WHERE id=? AND issue_id IS NULL AND runner IN (SELECT id FROM runners WHERE owner=?)",
                params![id,principal.id()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .ok_or(Error::Missing)?;
        if recovery.as_deref() == Some("cancelled") {
            return Ok(());
        }
        if finished || recovery.is_some() {
            return Err(Error::Conflict("agent run is already settled"));
        }

        cancel_active_run(&tx, &id, principal.id())?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn revoke_claim<'a>(
        &mut self,
        key: &str,
        project: Option<&str>,
        issue: impl Into<issues::OwnerIssueOperand<'a>>,
        claim: Uuid,
    ) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let principal = execution_access::direct_principal(&tx, &self.keys, key)?;
        let id = claim.to_string();
        let issue = issue.into().resolve(&tx, project)?;
        let (outcome, current, revoked_by_owner, version): (Option<String>, bool, bool, i64) = tx
            .query_row(
                "SELECT c.outcome,c.state_entry IS i.state_entry_version,
                    EXISTS(SELECT 1 FROM activity a WHERE a.claim_id=c.id
                           AND a.issue_id=c.issue_id AND a.run_id=c.run_id
                           AND a.kind='claim_revoked' AND a.actor=?4),i.version
                 FROM claims c JOIN issues i ON i.id=c.issue_id
                 JOIN runs r ON r.id=c.run_id AND r.agent_project=i.project_id
                 WHERE c.id=?1 AND i.id=?2 AND i.project_id=?3",
                params![
                    id,
                    issue,
                    project.unwrap_or(agent_work::PROJECT),
                    principal.id()
                ],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?
            .ok_or(Error::Missing)?;
        if revoked_by_owner {
            return if outcome.as_deref() == Some("revoked") {
                Ok(())
            } else {
                Err(Error::Conflict("inconsistent claim revocation"))
            };
        }
        if outcome.is_some() || !current {
            return Err(Error::Conflict("claim is no longer current"));
        }
        let next = version
            .checked_add(1)
            .ok_or(Error::Conflict("issue version exhausted"))?;
        tx.execute(
            "UPDATE issues SET version=? WHERE id=?",
            params![next, issue],
        )?;
        revoke_as(&tx, &id, principal.id())?;
        tx.commit()?;
        Ok(())
    }
}

pub(super) fn cancel_active_run(tx: &Transaction<'_>, id: &str, actor: &str) -> Result<()> {
    let claims = tx
        .prepare("SELECT id FROM claims WHERE run_id=? AND outcome IS NULL ORDER BY id")?
        .query_map([id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for claim in claims {
        revoke_as(tx, &claim, actor)?;
    }
    // Revokes the agent credential while retaining any admitted execution's stop hold.
    tx.execute("UPDATE runs SET recovery='cancelled' WHERE id=?", [id])?;
    agents::run_event(tx, "agent_cancelled", actor, id)?;
    record_settlement(tx, id, tx.last_insert_rowid())?;
    Ok(())
}

pub(super) fn revoke_as(tx: &Transaction<'_>, claim: &str, actor: &str) -> Result<()> {
    tx.execute(
        "UPDATE claims SET outcome='revoked' WHERE id=? AND outcome IS NULL",
        [claim],
    )?;
    agents::claim_event_as(tx, "claim_revoked", claim, Some(actor))
}
