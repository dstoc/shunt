//! Agents propose work and hand off claimed issues. The direct owner reviews.
use super::*;

pub(super) fn effective_blockers(db: &Connection, issue: &str) -> Result<Vec<HandoffBlocker>> {
    Ok(blockers::direct(db, issue)?
        .into_iter()
        .filter(blockers::Blocker::holds)
        .map(|b| HandoffBlocker {
            issue_id: b.issue_id,
            canonical_issue_id: b.canonical_issue_id,
        })
        .collect())
}

pub(super) fn handoff(db: &Connection, run: &str) -> Result<Option<Handoff>> {
    let row: Option<(i64, String)> = db
        .query_row(
            "SELECT base_version,blockers FROM run_handoffs WHERE run_id=?",
            [run],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    row.map(|(base_version, encoded)| {
        Ok(Handoff {
            base_version,
            blockers: serde_json::from_str(&encoded)?,
        })
    })
    .transpose()
}

pub(super) fn proposal(db: &Connection, child: &str) -> Result<Option<Value>> {
    Ok(db
        .query_row(
            "SELECT creator_run,requested_state,COALESCE(decision,'pending'),reviewer
        FROM proposals WHERE child=?",
            [child],
            |r| {
                Ok(json!({
                    "creator_run": r.get::<_, String>(0)?,
                    "requested_state": r.get::<_, String>(1)?,
                    "decision": r.get::<_, String>(2)?,
                    "reviewer": r.get::<_, Option<String>>(3)?,

                }))
            },
        )
        .optional()?)
}

impl Store {
    pub fn propose(
        &mut self,
        id: Uuid,
        key: &str,
        claim: Uuid,
        body: ProposeChild,
    ) -> Result<Created> {
        self.agent_transaction(id, key, body.execution_id, |tx, run| {
            let claim = claim.to_string();
            let (parent, _) = agents::current_claim(tx, run, &claim)?;
            blockers::validate_task(&body.task)?;
            let requested: String = tx.query_row(
                "SELECT s.id FROM workflow_heads h JOIN workflow_definitions d ON d.revision=h.revision
                 JOIN workflow_states s ON s.revision=d.revision AND s.id=coalesce(?1,d.initial)
                 WHERE h.id='default'",
                [body.requested_state.as_ref().map(WorkflowStateId::as_str)],
                |row| row.get(0),
            ).optional()?.ok_or(Error::Invalid("unknown requested workflow state"))?;
            let request_id = body.request_id.to_string();
            let existing = tx.query_row(
                "SELECT child,initial_task,requested_state,blocks_parent,
                    EXISTS(SELECT 1 FROM activity WHERE kind='issue_proposed' AND issue_id=p.child
                           AND run_id=p.creator_run AND claim_id=?3)
                 FROM proposals p WHERE creator_run=?1 AND request_id=?2",
                params![run, request_id, claim],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?, r.get::<_, bool>(3)?, r.get::<_, bool>(4)?)),
            ).optional()?;
            if let Some((child, task, state, linked, same_claim)) = existing {
                if !same_claim || task != body.task || state != requested || linked != body.blocks_parent {
                    return Err(Error::Conflict("request ID already used for a different proposal"));
                }
                return Ok(Created { issue_id: parse_id(&child)? });
            }

            restore::allow_work(tx)?;
            let issue_id = Uuid::new_v4();
            let child = issue_id.to_string();
            tx.execute(
                "INSERT INTO issues(id,task,workflow_state,state_entry_version) VALUES(?,?,NULL,NULL)",
                params![child, body.task],
            )?;
            tx.execute(
                "INSERT INTO proposals(child,creator_run,request_id,initial_task,requested_state,blocks_parent)
                 VALUES(?,?,?,?,?,?)",
                params![child, run, request_id, body.task, requested, body.blocks_parent],
            )?;
            tx.execute(
                "INSERT INTO activity(kind,actor,issue_id,run_id,claim_id,issue_version)
                 VALUES('issue_proposed',?1,?2,?1,?3,1)",
                params![run, child, claim],
            )?;
            let sequence = tx.last_insert_rowid();
            if body.blocks_parent {
                // The fresh child has no outgoing edge or duplicate pointer.
                tx.execute("INSERT INTO issue_blockers VALUES(?,?)", params![parent, child])?;
                blockers::related(tx, sequence, &parent, "blocking_relations_added", Some(run))?;
            }
            Ok(Created { issue_id })
        })
    }

    pub fn review(&mut self, user: &str, child: Uuid, body: Review) -> Result<()> {
        if !self.keys.user(user) {
            return Err(Error::Unauthorized);
        }
        let tx = self.db.transaction()?;
        let child = child.to_string();
        let (version, destination, prior): (i64, Option<String>, Option<String>) = tx.query_row(
            "SELECT i.version,p.requested_state,p.decision FROM issues i LEFT JOIN proposals p ON i.id=p.child
             WHERE i.id=?",
            [&child],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).optional()?.ok_or(Error::Missing)?;
        let destination =
            destination.ok_or(Error::Conflict("issue was not proposed for review"))?;
        if version != body.base_version || prior.is_some() {
            return Err(Error::Conflict(
                "review requires the current version of a pending proposal",
            ));
        }
        let before = blockers::affected_rows(&tx, &child)?;
        let (decision, kind) = match body.decision {
            ReviewDecision::Approve => {
                tx.execute(
                    "UPDATE issues SET workflow_state=?,state_entry_version=version+1,version=version+1
                     WHERE id=?",
                    params![destination, child],
                )?;
                ("approved", "proposal_approved")
            }
            ReviewDecision::Reject => {
                tx.execute("UPDATE issues SET version=version+1 WHERE id=?", [&child])?;
                ("rejected", "proposal_rejected")
            }
        };
        tx.execute(
            "UPDATE proposals SET decision=?,reviewer='user' WHERE child=?",
            params![decision, child],
        )?;
        event(&tx, kind, "user", &child, None)?;
        let sequence = tx.last_insert_rowid();
        for (dependent, rows) in before {
            if rows != blockers::direct(&tx, &dependent)? {
                blockers::related(
                    &tx,
                    sequence,
                    &dependent,
                    "blocker_resolution_changed",
                    None,
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn confirm_handoff(
        &mut self,
        id: Uuid,
        key: &str,
        body: ConfirmHandoff,
    ) -> Result<Handoff> {
        let access = RunAccess::Report(body.execution_id);
        self.with_run(id, key, access, |tx, run, _| {
            run.running()?;
            if let Some(receipt) = handoff(tx, &run.id)? {
                if receipt.base_version == body.base_version {
                    return Ok(receipt);
                }
                return Err(Error::Conflict(
                    "handoff already confirmed at a different version",
                ));
            }
            run.current_entry(tx)?;
            let version: i64 =
                tx.query_row("SELECT version FROM issues WHERE id=?", [&run.issue], |r| {
                    r.get(0)
                })?;
            if version != body.base_version {
                return Err(Error::Conflict(
                    "stale parent version; inspect the workflow again",
                ));
            }
            let blockers = effective_blockers(tx, &run.issue)?;
            if blockers.is_empty() {
                return Err(Error::Conflict("handoff requires an effective blocker"));
            }
            tx.execute(
                "INSERT INTO run_handoffs VALUES(?,?,?)",
                params![run.id, version, serde_json::to_string(&blockers)?],
            )?;
            changed(tx, "run_handoff_confirmed", &run.id, &run.issue, &run.id)?;
            Ok(Handoff {
                base_version: version,
                blockers,
            })
        })
    }
}
