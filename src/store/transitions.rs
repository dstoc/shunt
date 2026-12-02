//! Both credential domains commit the same versioned workflow operation.
use super::*;
use shunt::workflow::{Action, StateEntry, TransitionError};

const EXTERNAL_ACTOR: &str = "external:tracer";

impl Store {
    pub fn external_workflow(&self, id: Uuid, key: &str) -> Result<WorkflowView> {
        if !self.keys.external(key) {
            return Err(Error::Unauthorized);
        }
        workflow(&self.db, &id.to_string())
    }

    pub fn external_complete(
        &mut self,
        id: Uuid,
        key: &str,
        body: Complete,
    ) -> Result<WorkflowView> {
        if !self.keys.external(key) {
            return Err(Error::Unauthorized);
        }
        // An already expired claim keeps its actual deadline-based disposition.
        self.sweep_at((self.clock)())?;
        let tx = self.db.transaction()?;
        let result = complete(&tx, &id.to_string(), None, body)?;
        tx.commit()?;
        Ok(result)
    }

    pub fn run_workflow(&mut self, id: Uuid, key: &str) -> Result<WorkflowView> {
        self.with_run(id, key, |tx, run, _| {
            run.running()?;
            let mut view = workflow(tx, &run.issue)?;
            view.effective_blockers = proposals::effective_blockers(tx, &run.issue)?;
            Ok(view)
        })
    }

    pub fn run_complete(&mut self, id: Uuid, key: &str, body: Complete) -> Result<WorkflowView> {
        self.with_run(id, key, |tx, run, _| {
            run.running()?;
            complete(tx, &run.issue, Some(&run.id), body)
        })
    }
}

pub(super) fn workflow(db: &Connection, issue: &str) -> Result<WorkflowView> {
    let (state, entry_version, version, status) = db
        .query_row(
            "SELECT i.workflow_state,i.state_entry_version,i.version,
            CASE WHEN i.workflow_state IS NULL THEN
                CASE WHEN p.decision='rejected' THEN 'rejected' ELSE 'quarantined' END END
         FROM issues i LEFT JOIN proposals p ON p.child=i.id WHERE i.id=?",
            [issue],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get(2)?,
                    r.get(3)?,
                ))
            },
        )
        .optional()?
        .ok_or(Error::Missing)?;
    let state = state.map(WorkflowStateId::from);
    Ok(WorkflowView {
        issue_id: parse_id(issue)?,
        version,
        workflow_revision: WORKFLOW_REVISION,
        effective_blockers: vec![],
        status,
        available_actions: state
            .as_ref()
            .map_or(&[][..], WorkflowStateId::available_actions),
        entry: state
            .zip(entry_version)
            .map(|(state, entry_version)| StateEntry {
                state,
                entry_version,
            }),
    })
}

fn complete(
    tx: &Transaction<'_>,
    issue: &str,
    author_run: Option<&str>,
    body: Complete,
) -> Result<WorkflowView> {
    let current = workflow(tx, issue)?;
    let entry = current
        .entry
        .as_ref()
        .ok_or(Error::Conflict("issue has no approved workflow entry"))?;
    let next = entry
        .transition(Action::Complete, current.version, body.base_version)
        .map_err(|e| match e {
            TransitionError::StaleVersion => {
                Error::Conflict("stale base_version; GET the workflow again")
            }
            TransitionError::ActionUnavailable => {
                Error::Conflict("complete is unavailable in this state")
            }
            TransitionError::VersionExhausted => Error::Conflict("issue version exhausted"),
        })?;
    let actor = author_run.unwrap_or(EXTERNAL_ACTOR);
    let changed = tx.execute(
        "UPDATE issues SET version=?1,workflow_state=?2,state_entry_version=?1
         WHERE id=?3 AND version=?4 AND workflow_state=?5 AND state_entry_version=?6",
        params![
            next.entry_version,
            next.state.as_str(),
            issue,
            body.base_version,
            entry.state.as_str(),
            entry.entry_version
        ],
    )?;
    if changed != 1 {
        return Err(Error::Conflict("workflow changed; GET the workflow again"));
    }
    tx.execute(
        "INSERT INTO activity(kind,issue_id,actor,run_id,workflow_state,issue_version,
            action,from_state,from_entry_version,workflow_revision)
        VALUES('issue_transitioned',?,?,?,?,?,'complete',?,?,?)",
        params![
            issue,
            actor,
            author_run,
            next.state.as_str(),
            next.entry_version,
            entry.state.as_str(),
            entry.entry_version,
            WORKFLOW_REVISION
        ],
    )?;
    blockers::completed(tx, tx.last_insert_rowid(), issue)?;
    if let Some(run) = recovery::cancel_before_start(tx, issue)? {
        event(tx, "run_cancelled_before_start", actor, issue, Some(&run))?;
    }
    workflow(tx, issue)
}
