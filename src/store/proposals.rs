//! Quarantined agent proposals, supervisor decisions, and claim handoffs.
use std::collections::BTreeSet;

use super::*;

pub(super) fn effective_blockers(db: &Connection, issue: &str) -> Result<Vec<HandoffBlocker>> {
    let mut rows = blockers::direct(db, issue)?;
    rows.dedup_by(|a, b| a.issue_id == b.issue_id);
    Ok(rows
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
    pub(super) decision: String,
    reviewer: Option<String>,
}

pub(super) fn proposal(db: &Connection, child: &str) -> Result<Option<ProposalView>> {
    Ok(db
        .query_row(
            "SELECT p.creator_run,COALESCE(p.decision,'pending'),
                    coalesce(p.reviewer,'external:'||k.actor)
             FROM proposals p LEFT JOIN integration_key k ON k.id=p.review_integration
             WHERE p.child=?",
            [child],
            |r| {
                Ok(ProposalView {
                    creator_run: r.get(0)?,
                    decision: r.get(1)?,
                    reviewer: r.get(2)?,
                })
            },
        )
        .optional()?)
}

pub(super) fn verify_external_reviews(db: &Connection) -> anyhow::Result<()> {
    let valid: bool = db.query_row(
        "SELECT NOT EXISTS (
             SELECT 1 FROM proposals p JOIN issues i ON i.id=p.child
             LEFT JOIN integration_key actor ON actor.id=p.review_integration
             LEFT JOIN external_proposal_review_audit audit ON audit.child=p.child
             LEFT JOIN activity a ON a.sequence=audit.sequence
             LEFT JOIN integration_key_history key ON key.credential_id=audit.credential_id
             LEFT JOIN external_project_grants g ON g.grant_id=audit.grant_id
             LEFT JOIN workflow_definitions graph ON graph.revision=a.definition_revision
             WHERE p.review_integration IS NOT NULL AND (actor.id IS NULL
                OR a.kind IS NOT CASE p.decision WHEN 'approved' THEN 'proposal_approved'
                                                   WHEN 'rejected' THEN 'proposal_rejected' END
                OR a.issue_id IS NOT i.id OR a.issue_version IS NULL
                OR a.issue_version NOT BETWEEN 2 AND i.version
                OR a.run_id IS NOT NULL OR a.claim_id IS NOT NULL OR a.route_actor IS NOT NULL
                OR a.actor IS NOT ('external:'||actor.actor)
                OR CASE p.decision
                       WHEN 'approved' THEN a.workflow_state IS NOT graph.initial OR i.workflow_state IS NULL
                         OR (i.state_entry_version,i.workflow_state) IS NOT (
                             SELECT entry.issue_version,entry.workflow_state FROM activity entry
                             WHERE entry.issue_id=i.id AND entry.sequence>=a.sequence
                               AND entry.kind IN ('issue_created','proposal_approved','issue_transitioned','issue_directly_moved')
                             ORDER BY entry.issue_version DESC LIMIT 1
                         )
                       ELSE a.workflow_state IS NOT NULL OR i.workflow_state IS NOT NULL
                   END
                OR NOT EXISTS (
                   SELECT 1 FROM activity origin JOIN workflow_definitions original
                     ON original.revision=origin.definition_revision
                   WHERE origin.kind='issue_proposed' AND origin.issue_id=i.id
                     AND origin.sequence<a.sequence AND original.workflow_id=graph.workflow_id
                )
                OR graph.revision IS NOT (
                   SELECT publication.definition_revision FROM activity publication
                   JOIN workflow_definitions published ON published.revision=publication.definition_revision
                   WHERE publication.kind='workflow_definition_published'
                     AND published.workflow_id=graph.workflow_id AND publication.sequence<a.sequence
                   ORDER BY publication.sequence DESC LIMIT 1
                )
                OR key.integration_id IS NOT actor.id OR g.integration_id IS NOT actor.id
                OR g.review_proposals IS NOT 1 OR key.sequence>=a.sequence OR g.sequence>=a.sequence
                OR EXISTS (
                   SELECT 1 FROM integration_key_history changed
                   WHERE changed.integration_id=actor.id AND changed.sequence>key.sequence AND changed.sequence<a.sequence
                )
                OR EXISTS (
                   SELECT 1 FROM external_project_grants changed
                   WHERE changed.integration_id=actor.id AND changed.sequence>g.sequence AND changed.sequence<a.sequence
                )
                OR NOT EXISTS (
                   SELECT 1 FROM activity birth
                   WHERE birth.project_id=i.project_id AND birth.kind='project_created'
                     AND birth.sequence<a.sequence
                )
                OR NOT (g.scope='all' OR (g.scope='selected' AND EXISTS (
                   SELECT 1 FROM external_project_grant_members allowed
                   WHERE allowed.grant_id=g.grant_id AND allowed.project_id=i.project_id
                )))
                OR (SELECT count(*) FROM activity e WHERE e.issue_id=i.id
                    AND e.kind IN ('proposal_approved','proposal_rejected'))<>1)
         ) AND NOT EXISTS (
             SELECT 1 FROM external_proposal_review_audit audit JOIN proposals p ON p.child=audit.child
             WHERE p.review_integration IS NULL
         )",
        [],
        |r| r.get(0),
    )?;
    anyhow::ensure!(valid, "inconsistent integration proposal review");
    Ok(())
}

fn resolve_create_links(
    tx: &Transaction<'_>,
    project: &str,
    refs: &BTreeSet<String>,
) -> Result<BTreeSet<Uuid>> {
    refs.iter()
        .map(|reference| issues::resolve_scoped_issue(tx, project, reference))
        .collect()
}

impl Store {
    pub fn propose(&mut self, id: Uuid, key: &str, body: ProposeIssue) -> Result<Created> {
        self.agent_transaction(id, key, body.execution_id, |tx, run| {
            let (project, workflow): (String, String) = tx.query_row(
                "SELECT r.agent_project,h.id FROM runs r JOIN active_workflow_heads h ON h.id=r.agent_workflow
                 WHERE r.id=?",
                [run],
                |row| Ok((row.get(0)?, row.get(1)?)),
            ).optional()?.ok_or(Error::MissingWorkflow)?;
            let parent=body.parent.as_deref().map(|id|issues::resolve_scoped_issue(tx,&project,id)).transpose()?.map(|id|id.to_string());
            let blocked_by = resolve_create_links(tx, &project, &body.blocked_by)?;
            let blocks = resolve_create_links(tx, &project, &body.blocks)?;
            let relation_intent = serde_json::to_string(&(&blocked_by, &blocks))?;
            let request_id = body.request_id.to_string();
            let existing = tx.query_row(
                "SELECT child,initial_task,initial_description,initial_links,EXISTS(
                    SELECT 1 FROM activity WHERE kind='issue_proposed' AND issue_id=p.child
                      AND actor=p.creator_run AND run_id=p.creator_run AND claim_id IS NULL)
                 FROM proposals p WHERE creator_run=?1 AND request_id=?2",
                params![run, request_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?, r.get::<_, String>(3)?, r.get::<_, bool>(4)?)),
            ).optional()?;
            if let Some((child, title, description, links, attributed)) = existing {
                if blockers::birth_parent(tx,&child)?!=parent || !attributed || title != body.title || description != body.description || links != relation_intent {
                    return Err(Error::Conflict("request ID already used for a different proposal"));
                }
                return Ok(Created { issue_id: parse_id(&child)? });
            }

            restore::allow_work(tx)?;
            blockers::validate_title(&body.title)?;
            blockers::validate_description(body.description.as_deref())?;
            project_archive::allow_write(tx, &project)?;
            let issue_id = Uuid::new_v4();
            let child = issue_id.to_string();
            let number = issues::next_issue_number(tx, &project)?;
            tx.execute(
                "INSERT INTO issues(project_id,number,id,task,description,workflow_id,workflow_state,state_entry_version)
                 VALUES(?,?,?,?,?,?,NULL,NULL)",
                params![project, number, child, body.title, body.description, workflow],
            )?;
            tx.execute(
                "INSERT INTO proposals(child,creator_run,request_id,initial_task,initial_description,initial_links) VALUES(?,?,?,?,?,?)",
                params![child, run, request_id, body.title, body.description, relation_intent],
            )?;
            execution_access::initialize_issue(tx, &child, None)?;
            blockers::insert_create_blockers(tx, &project, &child, &blocked_by, &blocks)?;
            tx.execute(
                "INSERT INTO activity(kind,actor,issue_id,run_id,issue_version)
                 VALUES('issue_proposed',?1,?2,?1,1)",
                params![run, child],
            )?;
            let sequence = tx.last_insert_rowid();
            for peer in blocked_by.union(&blocks) {
                blockers::related(tx, sequence, &peer.to_string(), "blocking_relations_added", None)?;
            }
            blockers::attach_at_birth(tx,sequence,&child,parent.as_deref())?;
            for dependent in blocks {
                blockers::inherited_changed(tx,sequence,&dependent.to_string())?;
                blockers::record_blocked_reservation(tx, &dependent.to_string(), "server")?;
            }
            Ok(Created { issue_id })
        })
    }

    pub fn review(&mut self, user: &str, child: Uuid, body: Review) -> Result<()> {
        self.review_in_scope(user, None, child, body)
    }

    pub(crate) fn review_in_scope<'a>(
        &mut self,
        user: &str,
        project: Option<&str>,
        child: impl Into<issues::OwnerIssueOperand<'a>>,
        body: Review,
    ) -> Result<()> {
        let selected = project;
        let project = selected.unwrap_or(agent_work::PROJECT);
        let tx = self.db.transaction()?;
        let (actor, external) = match execution_access::direct_principal(&tx, &self.keys, user) {
            Ok(principal) => (principal.id().to_owned(), None),
            Err(Error::Unauthorized) if selected.is_some() => {
                let principal = integration_keys::authorize(
                    &tx,
                    &self.keys,
                    integration_keys::Proof::Bearer(user),
                )?;
                let grant = external_project_grants::project_grant_for(&tx, principal, project)?
                    .filter(|scope| {
                        scope
                            .grant
                            .capabilities
                            .contains(&crate::integration_grant::Capability::ReviewProposals)
                    })
                    .ok_or(Error::Unauthorized)?;
                let name = integration_keys::actor_name(&tx, principal.integration)?;
                (
                    format!("external:{name}"),
                    Some((principal, grant.grant.grant_id)),
                )
            }
            Err(error) => return Err(error),
        };
        let child = child.into().resolve(&tx, selected)?;
        let (version, proposed, prior): (i64, bool, Option<String>) = tx.query_row(
            "SELECT i.version,p.child IS NOT NULL,p.decision FROM issues i LEFT JOIN proposals p ON i.id=p.child
             WHERE i.id=? AND i.project_id=?",
            params![child, project],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).optional()?.ok_or(Error::Missing)?;
        if !proposed {
            return Err(Error::Conflict("issue was not proposed for review"));
        }
        if version != body.base_version || prior.is_some() {
            return Err(Error::Conflict(
                "review requires the current version of a pending proposal",
            ));
        }
        project_archive::allow_write(&tx, project)?;
        let before = blockers::affected_rows(&tx, &child)?;
        let (decision, kind) = match body.decision {
            ReviewDecision::Approve => {
                let destination: String = tx.query_row(
                    "SELECT d.initial FROM issues i JOIN active_workflow_heads h ON h.id=i.workflow_id
                     JOIN workflow_definitions d ON d.revision=h.revision WHERE i.id=?",
                    [&child],
                    |row| row.get(0),
                ).optional()?.ok_or(Error::MissingWorkflow)?;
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
            "UPDATE proposals SET decision=?,reviewer=?,review_integration=? WHERE child=?",
            params![
                decision,
                external.is_none().then_some(actor.as_str()),
                external.map(|(principal, _)| principal.integration.to_string()),
                child
            ],
        )?;
        event(&tx, kind, &actor, &child, None)?;
        let sequence = tx.last_insert_rowid();
        if let Some((principal, grant)) = external {
            tx.execute(
                "INSERT INTO external_proposal_review_audit(sequence,child,credential_id,grant_id)
                 VALUES(?,?,?,?)",
                params![
                    sequence,
                    child,
                    principal.credential.to_string(),
                    grant.to_string()
                ],
            )?;
        }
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

    #[cfg(test)]
    pub fn confirm_handoff(
        &mut self,
        id: Uuid,
        key: &str,
        issue: Uuid,
        body: ConfirmHandoff,
    ) -> Result<AgentHandoff> {
        self.confirm_handoff_reference(id, key, (&issue.to_string(), None), body)
    }

    pub(crate) fn confirm_handoff_reference(
        &mut self,
        id: Uuid,
        key: &str,
        (reference, selected): (&str, Option<&str>),
        body: ConfirmHandoff,
    ) -> Result<AgentHandoff> {
        self.agent_transaction(id, key, body.execution_id, |tx, run| {
            let (project, _) = agents::agent_scope(tx, run)?;
            if selected.is_some_and(|selected| selected != project && selected != AUTO_PROJECT_ID) {
                return Err(Error::Missing);
            }
            // Keep UUID handoff authorization and receipts on the existing claim queries.
            let issue = match Uuid::parse_str(reference) {
                Ok(id) => id,
                Err(_) => issues::resolve_project_path_issue(tx, &project, reference)?,
            }.to_string();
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
