//! Both credential domains commit the same versioned workflow operation.
use super::*;
use shunt::workflow::{Action, Actor, StateEntry, TransitionError, available_actions};

const EXTERNAL_ACTOR: &str = "external:tracer";

impl Store {
    pub fn external_workflow(&self, id: Uuid, key: &str) -> Result<WorkflowView> {
        if !self.keys.external(key) {
            return Err(Error::Unauthorized);
        }
        workflow(&self.db, &id.to_string(), Actor::External)
    }

    pub fn external_action(
        &mut self,
        id: Uuid,
        key: &str,
        action: Action,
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
        let result = change_state(&tx, &id.to_string(), None, action, body)?;
        tx.commit()?;
        Ok(result)
    }

    pub fn run_workflow(&mut self, id: Uuid, key: &str) -> Result<WorkflowView> {
        self.with_run(id, key, RunAccess::Read, |tx, run, _| {
            run.running()?;
            workflow(tx, &run.issue, Actor::Run)
        })
    }

    pub fn run_complete(
        &mut self,
        id: Uuid,
        key: &str,
        execution: Uuid,
        body: TakeAction,
    ) -> Result<WorkflowView> {
        self.with_run(id, key, RunAccess::Report(execution), |tx, run, _| {
            run.running()?;
            restore::allow_work(tx)?;
            change_state(tx, &run.issue, Some(&run.id), Action::Complete, body)
        })
    }
}

pub(super) fn workflow(db: &Connection, issue: &str, actor: Actor) -> Result<WorkflowView> {
    let (state, entry_version, version, revision, kind, status) = db
        .query_row(
            "SELECT i.workflow_state,i.state_entry_version,i.version,i.workflow_revision,s.kind,
              CASE WHEN i.workflow_state IS NULL THEN CASE WHEN p.decision='rejected' THEN 'rejected' ELSE 'quarantined' END END
             FROM issues i LEFT JOIN proposals p ON p.child=i.id LEFT JOIN workflow_states s
               ON (s.revision,s.id)=(i.workflow_revision,i.workflow_state) WHERE i.id=?",
            [issue],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?
        .ok_or(Error::Missing)?;
    let state = state.map(WorkflowStateId::from);
    Ok(WorkflowView {
        issue_id: parse_id(issue)?,
        version,
        workflow_revision: revision,
        available_actions: kind
            .as_deref()
            .map_or(&[][..], |k| available_actions(revision, k, actor)),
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

fn change_state(
    tx: &Transaction<'_>,
    issue: &str,
    author_run: Option<&str>,
    action: Action,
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
    let destination = if current.available_actions.contains(&action) {
        let state: String = tx.query_row(
            "SELECT id FROM workflow_states WHERE revision=? AND kind=?",
            params![current.workflow_revision, action.destination_kind()],
            |r| r.get(0),
        )?;
        Some(WorkflowStateId::from(state))
    } else {
        None
    };
    let next = entry
        .transition(destination, current.version, body.base_version)
        .map_err(|e| match e {
            TransitionError::StaleVersion => {
                Error::Conflict("stale base_version; GET the workflow again")
            }
            TransitionError::ActionUnavailable => {
                Error::Conflict("action unavailable for this actor and state")
            }
            TransitionError::VersionExhausted => Error::Conflict("issue version exhausted"),
        })?;
    let actor = author_run.unwrap_or(EXTERNAL_ACTOR);
    let changed = tx.execute(
        "UPDATE issues SET version=?1,workflow_state=?2,state_entry_version=?1
         WHERE id=?3 AND version=?4 AND workflow_state=?5 AND state_entry_version=?6 AND workflow_revision=?7",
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
        "INSERT INTO activity(kind,issue_id,actor,run_id,workflow_state,issue_version,
            action,from_state,from_entry_version,workflow_revision)
        VALUES('issue_transitioned',?,?,?,?,?,?,?,?,?)",
        params![
            issue,
            actor,
            author_run,
            next.state.as_str(),
            next.entry_version,
            action.name(),
            entry.state.as_str(),
            entry.entry_version,
            current.workflow_revision
        ],
    )?;
    if action.destination_kind() == "terminal" {
        blockers::completed(tx, tx.last_insert_rowid(), issue)?;
        if let Some(run) = recovery::cancel_before_start(tx, issue)? {
            event(tx, "run_cancelled_before_start", actor, issue, Some(&run))?;
        }
    }
    workflow(tx, issue, role)
}
