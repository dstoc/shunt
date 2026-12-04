//! Configured workflow actions use the same versioned transaction.
use super::*;
use shunt::workflow::{Actor, StateEntry, TransitionError};

const EXTERNAL_ACTOR: &str = "external:tracer";

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TerminalAction {
    pub base_version: i64,
    pub workflow_revision: u32,
    pub state_entry_version: i64,
    pub evidence_version: Option<Uuid>,
}

impl Store {
    pub(crate) fn actor_workflow(&mut self, id: Uuid, key: &str) -> Result<ExternalWorkflow> {
        if !self.keys.external(key) {
            return Err(Error::Unauthorized);
        }
        let tx = self.db.transaction()?;
        let mut view = workflow(&tx, &id.to_string(), Actor::External)?;
        let route_decision = agent_work::actor_route(&tx, id)?;
        if route_decision.is_none() {
            view.available_actions.clear();
        }
        tx.commit()?;
        Ok(ExternalWorkflow {
            view,
            route_decision,
        })
    }

    pub(crate) fn actor_action(
        &mut self,
        id: Uuid,
        key: &str,
        action: &str,
        body: ExternalAction,
    ) -> Result<WorkflowView> {
        if !self.keys.external(key) {
            return Err(Error::Unauthorized);
        }
        self.sweep_at((self.clock)())?;
        let tx = self.db.transaction()?;
        restore::allow_work(&tx)?;
        let issue = id.to_string();
        let current = workflow(&tx, &issue, Actor::External)?;
        if current.workflow_revision != body.workflow_revision {
            return Err(Error::Conflict(
                "stale workflow_revision. GET the workflow again",
            ));
        }
        if current.version != body.base_version {
            return Err(Error::Conflict(
                "stale base_version. GET the workflow again",
            ));
        }
        if agent_work::actor_route(&tx, id)? != Some(body.route_decision) {
            return Err(Error::Conflict(
                "stale or unauthorized route. GET the workflow again",
            ));
        }
        let result = change_state(
            &tx,
            &issue,
            None,
            None,
            action,
            TakeAction {
                base_version: body.base_version,
                evidence_version: body.evidence_version,
            },
        )?;
        tx.commit()?;
        Ok(result)
    }

    pub(crate) fn terminal_action(
        &mut self,
        id: Uuid,
        key: &str,
        action: &str,
        body: TerminalAction,
    ) -> Result<WorkflowView> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        self.sweep_at((self.clock)())?;
        let tx = self.db.transaction()?;
        restore::allow_work(&tx)?;
        let issue = id.to_string();
        // The current workflow format uses external edges for named terminal
        // returns. The direct user can take such an edge only from a terminal entry.
        let current = workflow(&tx, &issue, Actor::External)?;
        let terminal: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM issues i JOIN current_workflow_states s
             ON (s.workflow_id,s.id)=(i.workflow_id,i.workflow_state)
             WHERE i.id=? AND s.kind='terminal')",
            [&issue],
            |r| r.get(0),
        )?;
        if !terminal {
            return Err(Error::Conflict("this action requires a terminal issue"));
        }
        if current.workflow_revision != body.workflow_revision {
            return Err(Error::Conflict(
                "stale workflow_revision; inspect the issue again",
            ));
        }
        if current.entry.as_ref().map(|e| e.entry_version) != Some(body.state_entry_version) {
            return Err(Error::Conflict(
                "stale state_entry_version; inspect the issue again",
            ));
        }
        let result = apply_state(
            &tx,
            &issue,
            "user",
            None,
            None,
            action,
            TakeAction {
                base_version: body.base_version,
                evidence_version: body.evidence_version,
            },
        )?;
        tx.commit()?;
        Ok(result)
    }

    #[cfg(test)]
    pub fn external_action(
        &mut self,
        id: Uuid,
        key: &str,
        action: &str,
        body: TakeAction,
    ) -> Result<WorkflowView> {
        if !self.keys.external(key) {
            return Err(Error::Unauthorized);
        }
        // An already expired claim keeps its actual deadline-based disposition.
        self.sweep_at((self.clock)())?;
        let tx = self.db.transaction()?;
        if !self.keys.external(key) {
            return Err(Error::Unauthorized);
        }
        let result = change_state(&tx, &id.to_string(), None, None, action, body)?;
        tx.commit()?;
        Ok(result)
    }

    #[cfg(test)]
    pub fn run_action(
        &mut self,
        id: Uuid,
        key: &str,
        execution: Uuid,
        action: &str,
        body: TakeAction,
    ) -> Result<WorkflowView> {
        self.with_run(id, key, RunAccess::Report(execution), |tx, run, _| {
            run.running()?;
            restore::allow_work(tx)?;
            run.current_entry(tx)?;
            change_state(tx, &run.issue, Some(&run.id), None, action, body)
        })
    }
}

pub(super) fn workflow(db: &Connection, issue: &str, actor: Actor) -> Result<WorkflowView> {
    let (state, entry_version, version, revision, status) = db
        .query_row(
            "SELECT i.workflow_state,i.state_entry_version,i.version,h.revision,
              CASE WHEN i.workflow_state IS NULL THEN CASE WHEN p.decision='rejected' THEN 'rejected' ELSE 'quarantined' END END
             FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id
             LEFT JOIN proposals p ON p.child=i.id WHERE i.id=?",
            [issue],
            |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<i64>>(1)?,
                r.get(2)?,r.get(3)?,r.get(4)?)),
        )
        .optional()?
        .ok_or(Error::Missing)?;
    let available_actions = db
        .prepare(
            "SELECT action FROM workflow_edges WHERE revision=? AND source=?
           AND CASE WHEN ? THEN run ELSE external END ORDER BY action",
        )?
        .query_map(params![revision, state, actor == Actor::Run], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let state = state.map(WorkflowStateId::from);
    Ok(WorkflowView {
        issue_id: parse_id(issue)?,
        version,
        workflow_revision: revision,
        available_actions,
        effective_blockers: if actor == Actor::Run {
            proposals::effective_blockers(db, issue)?
        } else {
            vec![]
        },
        status,
        entry: state
            .zip(entry_version)
            .map(|(state, entry_version)| StateEntry {
                state,
                entry_version,
            }),
    })
}

pub(super) fn change_state(
    tx: &Transaction<'_>,
    issue: &str,
    author_run: Option<&str>,
    claim: Option<&str>,
    action: &str,
    body: TakeAction,
) -> Result<WorkflowView> {
    apply_state(
        tx,
        issue,
        author_run.unwrap_or(EXTERNAL_ACTOR),
        author_run,
        claim,
        action,
        body,
    )
}

fn apply_state(
    tx: &Transaction<'_>,
    issue: &str,
    actor: &str,
    author_run: Option<&str>,
    claim: Option<&str>,
    action: &str,
    body: TakeAction,
) -> Result<WorkflowView> {
    let role = if author_run.is_some() {
        Actor::Run
    } else {
        Actor::External
    };
    let current = workflow(tx, issue, role)?;
    let entry = current
        .entry
        .as_ref()
        .ok_or(Error::Conflict("issue has no approved workflow entry"))?;
    let edge = if current.available_actions.iter().any(|id| id == action) {
        Some(tx.query_row(
            "SELECT e.destination,s.kind,e.evidence_kind,e.evidence_name,source.kind
             FROM workflow_edges e JOIN workflow_states s ON (s.revision,s.id)=(e.revision,e.destination)
             JOIN workflow_states source ON (source.revision,source.id)=(e.revision,e.source)
             WHERE e.revision=? AND e.source=? AND e.action=?",
            params![current.workflow_revision, entry.state.as_str(),action],
            |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,
                     r.get::<_,Option<String>>(2)?,r.get::<_,Option<String>>(3)?,r.get::<_,String>(4)?)),
        )?)
    } else {
        None
    };
    let next = entry
        .transition(
            edge.as_ref()
                .map(|(to, _, _, _, _)| WorkflowStateId::from(to.clone())),
            current.version,
            body.base_version,
        )
        .map_err(|e| match e {
            TransitionError::StaleVersion => {
                Error::Conflict("stale base_version; GET the workflow again")
            }
            TransitionError::ActionUnavailable => {
                Error::Conflict("action unavailable for this actor and state")
            }
            TransitionError::VersionExhausted => Error::Conflict("issue version exhausted"),
        })?;
    let (_, destination_kind, kind, name, source_kind) =
        edge.ok_or(Error::Invalid("missing workflow edge"))?;
    let required = kind.zip(name);
    let evidence = match (required, body.evidence_version) {
        (None, None) => None,
        (Some((kind, name)), Some(id)) => {
            let id = id.to_string();
            let file = kind == "file";
            let lookup = if file {
                "SELECT EXISTS(SELECT 1 FROM artifact_versions WHERE id=? AND issue=? AND name=?)"
            } else {
                "SELECT EXISTS(SELECT 1 FROM artifact_folders WHERE id=? AND issue=? AND name=?)"
            };
            if !tx.query_row(lookup, params![id, issue, name], |r| r.get::<_, bool>(0))? {
                return Err(Error::Conflict(
                    "artifact version does not satisfy this action",
                ));
            }
            Some((file, id))
        }
        _ => {
            return Err(Error::Conflict(
                "action evidence does not match its requirement",
            ));
        }
    };
    let dependents = if source_kind == "terminal" {
        Some(blockers::affected_rows(tx, issue)?)
    } else {
        None
    };
    let changed = tx.execute(
        "UPDATE issues SET version=?1,workflow_state=?2,state_entry_version=?1
         WHERE id=?3 AND version=?4 AND workflow_state=?5 AND state_entry_version=?6
         AND EXISTS(SELECT 1 FROM workflow_heads h WHERE h.id=issues.workflow_id AND h.revision=?7)",
        params![
            next.entry_version,
            next.state.as_str(),
            issue,
            body.base_version,
            entry.state.as_str(),
            entry.entry_version,
            current.workflow_revision
        ],
    )?;
    if changed != 1 {
        return Err(Error::Conflict("workflow changed; GET the workflow again"));
    }
    tx.execute(
        "INSERT INTO activity(kind,issue_id,actor,run_id,claim_id,workflow_state,issue_version,
            action,from_state,from_entry_version,workflow_revision)
        VALUES('issue_transitioned',?,?,?,?,?,?,?,?,?,?)",
        params![
            issue,
            actor,
            author_run,
            claim,
            next.state.as_str(),
            next.entry_version,
            action,
            entry.state.as_str(),
            entry.entry_version,
            current.workflow_revision
        ],
    )?;
    let sequence = tx.last_insert_rowid();
    if claim.is_none() {
        agents::revoke_issue(tx, issue)?;
    }
    if let Some((file, id)) = evidence {
        tx.execute(
            "INSERT INTO transition_evidence(sequence,issue,file_id,folder_id) VALUES(?,?,?,?)",
            params![sequence, issue, file.then_some(&id), (!file).then_some(&id)],
        )?;
    }
    if let Some(before) = dependents {
        blockers::reopened(tx, sequence, before)?;
    }
    if destination_kind == "terminal" {
        blockers::completed(tx, sequence, issue)?;
    }
    if destination_kind != "active"
        && let Some(run) = recovery::cancel_before_start(tx, issue)?
    {
        pending_cancel::record_cancellation(tx, actor, issue, &run)?;
    }
    workflow(tx, issue, role)
}
