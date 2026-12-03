//! Resolve and commit pinned workflow edges for each authorized role.
use super::*;
use shunt::workflow::{Action, Actor, StateEntry, TransitionError, available_actions};

const EXTERNAL_ACTOR: &str = "external:tracer";

impl Store {
    fn issue_workflow_actor(&self, key: &str) -> Result<Actor> {
        if self.keys.external(key) {
            Ok(Actor::External)
        } else if self.keys.reviewer(key) {
            Ok(Actor::Reviewer)
        } else if self.keys.user(key) {
            Ok(Actor::Owner)
        } else {
            Err(Error::Unauthorized)
        }
    }

    fn issue_action_actor(&self, key: &str, action: Action) -> Result<Actor> {
        let actor = self.issue_workflow_actor(key)?;
        if !matches!(
            (actor, action),
            (Actor::External, Action::Activate | Action::Complete)
                | (Actor::Reviewer, Action::Accept)
                | (Actor::Owner, Action::Reopen)
        ) {
            return Err(Error::Unauthorized);
        }
        Ok(actor)
    }

    pub fn review_submission_content(
        &self,
        key: &str,
        issue: Uuid,
        submission: SubmittedEvidence,
        path: Option<String>,
    ) -> Result<Vec<u8>> {
        let actor = self.issue_action_actor(key, Action::Accept)?;
        review_scope(&self.db, &issue.to_string(), actor)?;
        let current = workflow(&self.db, &issue.to_string(), actor)?;
        let selected =
            matching_submission(&current, Some(submission)).ok_or(Error::MissingArtifact)?;
        let kind: String = self.db.query_row(
            "SELECT kind FROM review_submissions WHERE issue=? AND submission_version=?",
            params![issue.to_string(), selected.submission_version],
            |r| r.get(0),
        )?;
        match (kind.as_str(), path) {
            ("file", None) => artifacts::file_content(&self.db, issue, selected.version_id),
            ("folder", None) => Ok(serde_json::to_vec(&folders::entries(
                &self.db,
                &selected.version_id.to_string(),
            )?)?),
            ("folder", Some(path)) => self.member_content(issue, selected.version_id, path),
            _ => Err(Error::MissingArtifact),
        }
    }

    pub fn external_workflow(&self, id: Uuid, key: &str) -> Result<WorkflowView> {
        let actor = self.issue_workflow_actor(key)?;
        let issue = id.to_string();
        review_scope(&self.db, &issue, actor)?;
        workflow(&self.db, &issue, actor)
    }

    pub fn external_action(
        &mut self,
        id: Uuid,
        key: &str,
        action: Action,
        body: TakeAction,
    ) -> Result<WorkflowView> {
        self.issue_action(id, key, action, body, None)
    }

    pub fn review_accept(
        &mut self,
        id: Uuid,
        key: &str,
        body: AcceptReview,
    ) -> Result<WorkflowView> {
        self.issue_action(
            id,
            key,
            Action::Accept,
            TakeAction {
                base_version: body.base_version,
            },
            body.submission,
        )
    }

    fn issue_action(
        &mut self,
        id: Uuid,
        key: &str,
        action: Action,
        body: TakeAction,
        submission: Option<SubmittedEvidence>,
    ) -> Result<WorkflowView> {
        let actor = self.issue_action_actor(key, action)?;
        // An already expired claim keeps its actual deadline-based disposition.
        if action != Action::Accept {
            self.sweep_at((self.clock)())?;
        }
        let tx = self.db.transaction()?;
        let issue = id.to_string();
        review_scope(&tx, &issue, actor)?;
        let result = change_state(&tx, &issue, actor, None, action, body, submission)?;
        tx.commit()?;
        Ok(result)
    }

    pub fn run_workflow(&mut self, id: Uuid, key: &str) -> Result<WorkflowView> {
        self.with_run(id, key, RunAccess::Read, |tx, run, _| {
            run.running()?;
            let launch = serde_json::from_str(&run.launch)?;
            Ok(resolve(tx, &run.issue, Actor::Run, Some(&launch))?.0)
        })
    }

    pub fn run_action(
        &mut self,
        id: Uuid,
        key: &str,
        execution: Uuid,
        action: Action,
        body: TakeAction,
    ) -> Result<WorkflowView> {
        if !matches!(action, Action::Complete | Action::SubmitForReview) {
            return Err(Error::Unauthorized);
        }
        self.with_run(id, key, RunAccess::Report(execution), |tx, run, _| {
            run.running()?;
            restore::allow_work(tx)?;
            let launch = serde_json::from_str(&run.launch)?;
            change_state(
                tx,
                &run.issue,
                Actor::Run,
                Some((&run.id, &launch)),
                action,
                body,
                None,
            )
        })
    }
}

fn review_scope(db: &Connection, issue: &str, actor: Actor) -> Result<()> {
    if !matches!(actor, Actor::Owner | Actor::Reviewer) {
        return Ok(());
    }
    let allowed: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM issues i
         JOIN workflow_states s ON (s.revision,s.id)=(i.workflow_revision,i.workflow_state)
         WHERE i.id=? AND (? OR s.kind IN ('review','terminal'))
           AND EXISTS(SELECT 1 FROM workflow_states r WHERE r.revision=i.workflow_revision AND r.kind='review'))",
        params![issue, actor == Actor::Owner],
        |r| r.get(0),
    )?;
    if !allowed {
        return Err(Error::Unauthorized);
    }
    Ok(())
}

pub(super) fn workflow(db: &Connection, issue: &str, actor: Actor) -> Result<WorkflowView> {
    Ok(resolve(db, issue, actor, None)?.0)
}

struct Edge {
    action: Action,
    destination: WorkflowStateId,
}

fn resolve(
    db: &Connection,
    issue: &str,
    actor: Actor,
    launch: Option<&Launch>,
) -> Result<(WorkflowView, Vec<Edge>)> {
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
    let review_evidence = if matches!(actor, Actor::Reviewer | Actor::Owner) {
        review_evidence::selection(db, issue)?
    } else {
        None
    };
    let mut edges = Vec::new();
    if let (Some(kind), Some(state), Some(entry_version)) =
        (kind.as_deref(), state.as_ref(), entry_version)
    {
        let mut stmt = db.prepare("SELECT kind,id FROM workflow_states WHERE revision=?")?;
        let states = stmt
            .query_map([revision], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<std::collections::BTreeMap<_, _>>>()?;
        for &action in available_actions(revision, kind, actor, states.contains_key("review")) {
            if action == Action::SubmitForReview
                && !launch.is_some_and(|snapshot| {
                    snapshot.workflow_revision == revision
                        && snapshot.workflow_state == *state
                        && snapshot.state_entry_version == entry_version
                })
            {
                continue;
            }
            if action == Action::Accept
                && (review_evidence
                    .as_ref()
                    .is_none_or(|proof| proof.selected.is_none())
                    || blockers::direct(db, issue)?
                        .iter()
                        .any(blockers::Blocker::holds))
            {
                continue;
            }
            let destination = states
                .get(action.destination_kind())
                .ok_or(Error::Invalid("incomplete workflow definition"))?;
            edges.push(Edge {
                action,
                destination: WorkflowStateId::from(destination.clone()),
            });
        }
    }
    Ok((
        WorkflowView {
            issue_id: parse_id(issue)?,
            version,
            workflow_revision: revision,
            available_actions: edges.iter().map(|edge| edge.action).collect(),
            review_evidence,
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
        },
        edges,
    ))
}

fn matching_submission(
    view: &WorkflowView,
    requested: Option<SubmittedEvidence>,
) -> Option<SubmittedEvidence> {
    view.review_evidence.as_ref()?.selected.filter(|selected| {
        view.available_actions.contains(&Action::Accept) && Some(*selected) == requested
    })
}

fn change_state(
    tx: &Transaction<'_>,
    issue: &str,
    role: Actor,
    run: Option<(&str, &Launch)>,
    action: Action,
    body: TakeAction,
    submission: Option<SubmittedEvidence>,
) -> Result<WorkflowView> {
    let (current, edges) = resolve(tx, issue, role, run.map(|(_, launch)| launch))?;
    let entry = current
        .entry
        .as_ref()
        .ok_or(Error::Conflict("issue has no approved workflow entry"))?;
    let destination = edges
        .into_iter()
        .find(|edge| edge.action == action)
        .map(|edge| edge.destination);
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
    let selected = if action == Action::Accept {
        Some(
            matching_submission(&current, submission)
                .ok_or(Error::Conflict("stale or missing Review submission"))?,
        )
    } else {
        None
    };
    let related_before = if action == Action::Reopen {
        blockers::affected_rows(tx, issue)?
    } else {
        Default::default()
    };
    let author_run = run.map(|(id, _)| id);
    let actor = match role {
        Actor::Run => author_run.expect("run role has an author"),
        Actor::External => EXTERNAL_ACTOR,
        Actor::Owner => "user",
        Actor::Reviewer => "external:reviewer",
    };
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
    let sequence = tx.last_insert_rowid();
    if let Some(selected) = selected {
        review_evidence::accepted(
            tx,
            issue,
            current.workflow_revision,
            entry.entry_version,
            selected,
            next.entry_version,
            actor,
        )?;
    }
    if action.destination_kind() == "terminal" {
        blockers::completed(tx, sequence, issue)?;
        if let Some(run) = recovery::cancel_before_start(tx, issue)? {
            event(tx, "run_cancelled_before_start", actor, issue, Some(&run))?;
        }
    }
    if action == Action::Reopen {
        blockers::reopened(tx, sequence, related_before)?;
    }
    Ok(resolve(tx, issue, role, run.map(|(_, launch)| launch))?.0)
}
