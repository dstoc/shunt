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

pub(super) fn visible_blockers(
    db: &Connection,
    project: &str,
    blockers: Vec<HandoffBlocker>,
) -> Result<Vec<HandoffBlocker>> {
    let mut same_project = db.prepare(
        "SELECT EXISTS(SELECT 1 FROM issues WHERE id=?1 AND project_id=?3)
            AND EXISTS(SELECT 1 FROM issues WHERE id=?2 AND project_id=?3)",
    )?;
    let mut visible = Vec::new();
    for blocker in blockers {
        if same_project.query_row(
            params![blocker.issue_id, blocker.canonical_issue_id, project],
            |row| row.get(0),
        )? {
            visible.push(blocker);
        }
    }
    Ok(visible)
}

fn agent_handoff(db: &Connection, project: &str, proof: Handoff) -> Result<AgentHandoff> {
    let total = proof.blockers.len();
    let blockers = visible_blockers(db, project, proof.blockers)?;
    Ok(AgentHandoff {
        has_hidden_blocker: blockers.len() < total,
        proof: Handoff {
            base_version: proof.base_version,
            blockers,
        },
    })
}

pub(super) fn decode_handoff(base_version: i64, blockers: &str) -> Result<Handoff> {
    Ok(Handoff {
        base_version,
        blockers: serde_json::from_str(blockers)?,
    })
}

#[derive(serde::Serialize, ts_rs::TS)]
pub(super) struct ProposalView {
    creator_run: String,
    requested_state: String,
    pub(super) decision: String,
    reviewer: Option<String>,
}

pub(super) fn proposal(db: &Connection, child: &str) -> Result<Option<ProposalView>> {
    Ok(db
        .query_row(
            "SELECT creator_run,requested_state,COALESCE(decision,'pending'),reviewer
        FROM proposals WHERE child=?",
            [child],
            |r| {
                Ok(ProposalView {
                    creator_run: r.get(0)?,
                    requested_state: r.get(1)?,
                    decision: r.get(2)?,
                    reviewer: r.get(3)?,
                })
            },
        )
        .optional()?)
}

impl Store {
    pub fn propose(
        &mut self,
        id: Uuid,
        key: &str,
        parent: Uuid,
        body: ProposeChild,
    ) -> Result<Created> {
        self.agent_transaction(id, key, body.execution_id, |tx, run| {
            let parent = parent.to_string();
            let requested_input = body.requested_state.as_ref().map(WorkflowStateId::as_str);
            // The live agent may replay a committed proposal after claim release.
            // The proposal event binds that receipt to its original claim.
            let request_id = body.request_id.to_string();
            let existing = tx.query_row(
                "SELECT child,initial_task,requested_state_input,blocks_parent,
                    c.run_id=p.creator_run AND c.issue_id=?3 AND p.parent_base_version=?4 AND EXISTS(
                        SELECT 1 FROM activity WHERE kind='issue_proposed' AND issue_id=p.child
                            AND actor=p.creator_run AND run_id=p.creator_run AND claim_id=p.creator_claim)
                 FROM proposals p JOIN claims c ON c.id=p.creator_claim
                 WHERE p.creator_run=?1 AND p.request_id=?2",
                params![run, request_id, parent, body.parent_base_version],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?, r.get::<_, bool>(3)?, r.get::<_, bool>(4)?)),
            ).optional()?;
            if let Some((child, task, state, linked, same_parent_observation)) = existing {
                if !same_parent_observation || task != body.task || state.as_deref() != requested_input || linked != body.blocks_parent {
                    return Err(Error::Conflict("request ID already used for a different proposal"));
                }
                return Ok(Created { issue_id: parse_id(&child)? });
            }

            let claim = agents::live_claim_for_issue(tx, run, &parent)?;
            issues::require_agent_issue(tx, run, &parent)?;
            let (_, version) = agents::current_claim(tx, run, &claim)?;
            restore::allow_work(tx)?;
            if body.parent_base_version <= 0 {
                return Err(Error::Invalid("expected a positive parent issue version"));
            }
            if version != body.parent_base_version {
                return Err(Error::Conflict("stale parent version; inspect the issue again"));
            }
            if body.blocks_parent && version == i64::MAX {
                return Err(Error::Conflict("issue version exhausted"));
            }
            blockers::validate_task(&body.task)?;
            let (project, workflow, requested): (String, String, String) = tx.query_row(
                "SELECT i.project_id,h.id,s.id FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id
                 JOIN workflow_definitions d ON d.revision=h.revision
                 JOIN workflow_states s ON s.revision=d.revision AND s.id=coalesce(?1,d.initial)
                 WHERE i.id=?2",
                params![requested_input, parent],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            ).optional()?.ok_or(Error::Invalid("unknown requested workflow state"))?;
            let issue_id = Uuid::new_v4();
            let child = issue_id.to_string();
            let number = issues::next_issue_number(tx, &project)?;
            tx.execute(
                "INSERT INTO issues(project_id,number,id,task,workflow_id,workflow_state,state_entry_version)
                 VALUES(?,?,?,?,?,NULL,NULL)",
                params![project, number, child, body.task, workflow],
            )?;
            tx.execute(
                "INSERT INTO proposals(child,creator_run,creator_claim,request_id,initial_task,requested_state,
                    requested_state_input,parent_base_version,blocks_parent) VALUES(?,?,?,?,?,?,?,?,?)",
                params![child, run, claim, request_id, body.task, requested, requested_input, body.parent_base_version, body.blocks_parent],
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
        self.review_in_scope(user, None, child, body)
    }

    pub(crate) fn review_in_scope(
        &mut self,
        user: &str,
        project: Option<&str>,
        child: Uuid,
        body: Review,
    ) -> Result<()> {
        let project = match project {
            Some(project) => self.owner_registry_project(user, project)?,
            None => self.owner_issue_project(user, None)?,
        };
        let tx = self.db.transaction()?;
        let child = child.to_string();
        let (version, destination, prior): (i64, Option<String>, Option<String>) = tx.query_row(
            "SELECT i.version,p.requested_state,p.decision FROM issues i LEFT JOIN proposals p ON i.id=p.child
             WHERE i.id=? AND i.project_id=?",
            params![child, project],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).optional()?.ok_or(Error::Missing)?;
        let destination =
            destination.ok_or(Error::Conflict("issue was not proposed for review"))?;
        if version != body.base_version || prior.is_some() {
            return Err(Error::Conflict(
                "review requires the current version of a pending proposal",
            ));
        }
        project_archive::allow_write(&tx, project)?;
        let before = blockers::affected_rows(&tx, &child)?;
        let (decision, kind) = match body.decision {
            ReviewDecision::Approve => {
                let valid: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM issues i JOIN current_workflow_states s
                     ON s.workflow_id=i.workflow_id WHERE i.id=? AND s.id=?)",
                    params![child, destination],
                    |row| row.get(0),
                )?;
                if !valid {
                    return Err(Error::Conflict(
                        "proposed state is no longer in the workflow",
                    ));
                }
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
        issue: Uuid,
        body: ConfirmHandoff,
    ) -> Result<AgentHandoff> {
        self.agent_transaction(id, key, body.execution_id, |tx, run| {
            let issue = issue.to_string();
            let (project, _) = agents::agent_scope(tx, run)?;
            let prior = {
                // The run/issue prefix and state-entry upper bound narrow the
                // history scan. A second exact row indicates inconsistent history.
                let mut statement = tx.prepare(
                    "SELECT h.blockers FROM claims c
                     JOIN issues i ON i.id=c.issue_id JOIN claim_handoffs h ON h.claim_id=c.id
                     WHERE c.run_id=?1 AND c.issue_id=?2 AND i.project_id=?3
                       AND c.state_entry<=?4 AND c.outcome='handed_off' AND h.base_version=?4
                     LIMIT 2",
                )?;
                let mut rows = statement.query(params![run, issue, project, body.base_version])?;
                let prior = rows
                    .next()?
                    .map(|row| row.get::<_, String>(0))
                    .transpose()?;
                if rows.next()?.is_some() {
                    return Err(Error::Conflict("ambiguous handoff receipt"));
                }
                prior
            };
            if let Some(blockers) = prior {
                return agent_handoff(tx, &project, decode_handoff(body.base_version, &blockers)?);
            }

            let (claim, version): (String, i64) = tx
                .query_row(
                    "SELECT c.id,i.version FROM claims c JOIN issues i ON i.id=c.issue_id
                     WHERE c.issue_id=?1 AND c.run_id=?2 AND c.outcome IS NULL
                       AND i.project_id=?3 AND c.state_entry=i.state_entry_version AND i.manually_parked=0",
                    params![issue, run, project],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?
                .ok_or(Error::Unauthorized)?;
            restore::allow_work(tx)?;
            if version != body.base_version {
                return Err(Error::Conflict(
                    "stale parent version; inspect the workflow again",
                ));
            }
            let blockers = effective_blockers(tx, &issue)?;
            if blockers.is_empty() {
                return Err(Error::Conflict("handoff requires an effective blocker"));
            }
            tx.execute(
                "INSERT INTO claim_handoffs(claim_id,base_version,blockers) VALUES(?,?,?)",
                params![claim, version, serde_json::to_string(&blockers)?],
            )?;
            tx.execute(
                "UPDATE claims SET outcome='handed_off' WHERE id=?",
                [&claim],
            )?;
            tx.execute(
                "UPDATE issues SET strikes=0,version=version+1 WHERE id=?",
                [&issue],
            )?;
            agents::claim_event(tx, "claim_handoff_confirmed", &claim)?;
            agent_handoff(
                tx,
                &project,
                Handoff {
                    base_version: version,
                    blockers,
                },
            )
        })
    }
}
