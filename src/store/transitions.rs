//! Both credential domains commit the same versioned workflow operation.
use std::collections::HashMap;

use super::*;
use shunt::artifact_gate::{CurrentArtifactVersion, GateStatus, evaluate_artifact_gates};
use shunt::workflow::{Actor, StateEntry, TransitionError};
use shunt::workflow_graph::{ArtifactKind, ArtifactRequirement};

const EXTERNAL_ACTOR: &str = "external:tracer";

// Authorization and activity attribution travel together to the writer.
pub(super) enum ActionAuthor<'a> {
    Agent(&'a str),
    External,
    User,
}

impl Store {
    pub(crate) fn actor_workflow(&mut self, id: Uuid, key: &str) -> Result<ExternalWorkflow> {
        if self.keys.user(key) {
            let view = workflow(&self.db, &id.to_string(), Actor::User)?;
            return Ok(ExternalWorkflow {
                view,
                route_decision: None,
            });
        }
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
        check_versions(&current, body.workflow_revision, body.base_version)?;
        if agent_work::actor_route(&tx, id)? != Some(body.route_decision) {
            return Err(Error::Conflict(
                "stale or unauthorized route. GET the workflow again",
            ));
        }
        let result = change_state(
            &tx,
            &issue,
            ActionAuthor::External,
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

    pub(crate) fn move_issue(&mut self, key: &str, id: Uuid, body: DirectMove) -> Result<()> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        self.sweep_at((self.clock)())?;
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        restore::allow_work(&tx)?;
        let issue = id.to_string();
        let current = workflow(&tx, &issue, Actor::User)?;
        check_versions(&current, body.workflow_revision, body.base_version)?;
        let entry = current
            .entry
            .ok_or(Error::Conflict("issue has no approved workflow entry"))?;
        let destination = body.state.to_string();
        let valid: bool = tx.query_row(
            "SELECT count(*)=2 FROM workflow_states
             WHERE revision=? AND kind='active' AND id IN (?,?)",
            params![current.workflow_revision, entry.state.as_str(), destination],
            |row| row.get(0),
        )?;
        if !valid {
            return Err(Error::Conflict(
                "direct move requires two distinct active states in the current workflow",
            ));
        }
        let next = StateEntry {
            state: WorkflowStateId::from(destination),
            entry_version: current
                .version
                .checked_add(1)
                .ok_or(Error::Conflict("issue version exhausted"))?,
        };
        let claim: Option<String> = tx
            .query_row(
                "SELECT id FROM claims WHERE issue_id=? AND state_entry=? AND outcome IS NULL",
                params![issue, entry.entry_version],
                |row| row.get(0),
            )
            .optional()?;
        write_entry(
            &tx,
            &issue,
            &entry,
            &next,
            body.base_version,
            current.workflow_revision,
        )?;
        tx.execute(
            "INSERT INTO activity(kind,issue_id,actor,workflow_state,issue_version,
                from_state,from_entry_version,workflow_revision)
             VALUES('issue_directly_moved',?,'user',?,?,?,?,?)",
            params![
                issue,
                next.state.as_str(),
                next.entry_version,
                entry.state.as_str(),
                entry.entry_version,
                current.workflow_revision
            ],
        )?;
        if let Some(claim) = claim {
            super::agent_controls::revoke(&tx, &claim)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn lifecycle_action(
        &mut self,
        id: Uuid,
        key: &str,
        action: &str,
        body: LifecycleAction,
    ) -> Result<WorkflowView> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        self.sweep_at((self.clock)())?;
        let tx = self.db.transaction()?;
        restore::allow_work(&tx)?;
        let issue = id.to_string();
        let current = workflow(&tx, &issue, Actor::User)?;
        check_versions(&current, body.workflow_revision, body.base_version)?;
        let view = change_state(
            &tx,
            &issue,
            ActionAuthor::User,
            None,
            action,
            TakeAction {
                base_version: body.base_version,
                evidence_version: body.evidence_version,
            },
        )?;
        tx.commit()?;
        Ok(view)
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
        let result = change_state(
            &tx,
            &id.to_string(),
            ActionAuthor::External,
            None,
            action,
            body,
        )?;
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
            change_state(
                tx,
                &run.issue,
                ActionAuthor::Agent(&run.id),
                None,
                action,
                body,
            )
        })
    }
}

fn check_versions(view: &WorkflowView, revision: u32, version: i64) -> Result<()> {
    if view.workflow_revision != revision {
        return Err(Error::Conflict(
            "stale workflow_revision. GET the workflow again",
        ));
    }
    if view.version != version {
        return Err(Error::Conflict(
            "stale base_version. GET the workflow again",
        ));
    }
    Ok(())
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
            "SELECT e.action FROM workflow_edges e
             JOIN workflow_states source ON (source.revision,source.id)=(e.revision,e.source)
             JOIN workflow_states destination ON (destination.revision,destination.id)=(e.revision,e.destination)
             WHERE e.revision=? AND e.source=? AND
                ((? AND e.run) OR (? AND e.external) OR
                 (? AND e.user_action AND source.kind IN ('backlog','terminal') AND destination.kind='active'))
             ORDER BY e.action",
        )?
        .query_map(params![revision,state,actor == Actor::Run,actor == Actor::External,actor == Actor::User], |r| r.get(0))?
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
    author: ActionAuthor<'_>,
    claim: Option<&str>,
    action: &str,
    body: TakeAction,
) -> Result<WorkflowView> {
    let (role, actor, author_run) = match author {
        ActionAuthor::Agent(run) => (Actor::Run, run, Some(run)),
        ActionAuthor::External => (Actor::External, EXTERNAL_ACTOR, None),
        ActionAuthor::User => (Actor::User, "user", None),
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
            let kind = match kind.as_str() {
                "file" => ArtifactKind::File,
                "folder" => ArtifactKind::Folder,
                _ => return Err(Error::InvalidActivity),
            };
            require_current_evidence(tx, issue, entry.entry_version, name, kind, id)?;
            Some((kind == ArtifactKind::File, id.to_string()))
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
    write_entry(
        tx,
        issue,
        entry,
        &next,
        body.base_version,
        current.workflow_revision,
    )?;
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

fn write_entry(
    tx: &Transaction<'_>,
    issue: &str,
    entry: &StateEntry,
    next: &StateEntry,
    base_version: i64,
    workflow_revision: u32,
) -> Result<()> {
    let changed = tx.execute(
        "UPDATE issues SET version=?1,workflow_state=?2,state_entry_version=?1
         WHERE id=?3 AND version=?4 AND workflow_state=?5 AND state_entry_version=?6
         AND EXISTS(SELECT 1 FROM workflow_heads h WHERE h.id=issues.workflow_id AND h.revision=?7)",
        params![
            next.entry_version,
            next.state.as_str(),
            issue,
            base_version,
            entry.state.as_str(),
            entry.entry_version,
            workflow_revision
        ],
    )?;
    if changed != 1 {
        return Err(Error::Conflict("workflow changed; GET the workflow again"));
    }
    Ok(())
}

fn require_current_evidence(
    tx: &Transaction<'_>,
    issue: &str,
    entry: i64,
    name: String,
    kind: ArtifactKind,
    supplied: Uuid,
) -> Result<()> {
    const CONFLICT: &str = "artifact version does not satisfy this action";
    // Both publishers consume the same issue version. Resolve the latest
    // publication for this name before checking kind, visit, or supplied ID.
    let mut query = tx.prepare(
        "SELECT id,state_entry_version,1 AS is_file,base_version FROM artifact_versions
         WHERE issue=?1 AND name=?2
         UNION ALL
         SELECT id,state_entry_version,0,base_version FROM artifact_folders
         WHERE issue=?1 AND name=?2
         ORDER BY base_version DESC LIMIT 2",
    )?;
    let mut rows = query.query(params![issue, name])?;
    let row = rows.next()?.ok_or(Error::Conflict(CONFLICT))?;
    let version = CurrentArtifactVersion {
        version_id: parse_id(&row.get::<_, String>(0)?)?,
        state_entry_version: row.get(1)?,
        kind: if row.get(2)? {
            ArtifactKind::File
        } else {
            ArtifactKind::Folder
        },
        content_type: None,
    };
    let base: i64 = row.get(3)?;
    if rows.next()?.map(|row| row.get(3)).transpose()? == Some(base) {
        return Err(Error::InvalidActivity);
    }
    let current = HashMap::from([(name.as_str(), version)]);
    let requirement = ArtifactRequirement {
        name: name.clone(),
        kind: Some(kind),
        content_type_prefix: None,
    };
    if evaluate_artifact_gates(&[requirement], entry, &current)
        != [GateStatus::Satisfied {
            version_id: supplied,
        }]
    {
        return Err(Error::Conflict(CONFLICT));
    }
    Ok(())
}
