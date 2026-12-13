//! Configured workflow actions share one versioned state and evidence writer.

use super::*;
use std::collections::BTreeMap;

use shunt::workflow::{Actor, StateEntry, TransitionError};
use shunt::workflow_graph::MAX_REQUIREMENTS;
use shunt_policy::Destination;

// Authorization and activity attribution travel together to the writer.
pub(super) enum ActionAuthor<'a> {
    Agent(&'a str),
    #[cfg(test)]
    External {
        actor: &'a str,
        credential: Uuid,
    },
    QualifiedExternal {
        actor: &'a str,
        project: &'a str,
        grant_id: Uuid,
        credential: Uuid,
    },
    User(&'a str),
    RoutedUser(&'a str),
}

#[derive(Clone, Copy)]
enum OwnerLifecycle<'a> {
    Configured,
    Backlog(Option<&'a str>),
}

enum IntegrationIssue<'a> {
    Legacy(Uuid),
    Qualified(&'a str),
}

impl<'a> OwnerLifecycle<'a> {
    fn project(self, store: &Store, key: &str) -> Result<(&'a str, execution_access::Principal)> {
        let selector = match self {
            Self::Configured => None,
            Self::Backlog(project) => project,
        };
        store.work_project(key, selector)
    }

    fn permits_entry(self, db: &Connection, view: &WorkflowView) -> Result<bool> {
        if matches!(self, Self::Configured) {
            return Ok(true);
        }
        is_backlog(db, view)
    }
}

fn is_backlog(db: &Connection, view: &WorkflowView) -> Result<bool> {
    entry_is(db, view, "backlog")
}

fn entry_is(db: &Connection, view: &WorkflowView, kind: &str) -> Result<bool> {
    let Some(entry) = view.entry.as_ref() else {
        return Ok(false);
    };
    Ok(db.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM workflow_states WHERE revision=? AND id=? AND kind=?
         )",
        params![view.workflow_revision, entry.state.as_str(), kind],
        |row| row.get(0),
    )?)
}

fn direct_route_allows(
    tx: &Transaction<'_>,
    issue: Uuid,
    project: &str,
    principal: &execution_access::Principal,
) -> Result<bool> {
    use agent_routes::RouteView::Routed;

    Ok(
        match agent_routes::inspect(tx, issue, project, agent_work::route_status(tx, issue)?)? {
            Routed {
                destination: Destination::User { user_id },
                ..
            } => user_id == principal.route_id(tx)?,
            Routed {
                destination: Destination::AnyUser | Destination::AnyActor,
                ..
            } => true,
            _ => false,
        },
    )
}

fn owner_workflow_issue(
    db: &Connection,
    project: &str,
    scoped: bool,
    reference: &str,
) -> Result<String> {
    if scoped {
        return Ok(issues::resolve_project_path_issue(db, project, reference)?.to_string());
    }
    let issue = Uuid::parse_str(reference)
        .map_err(|_| Error::Invalid("numbered issue references require a project ID"))?
        .to_string();
    issues::require_project_issue(db, project, &issue)?;
    Ok(issue)
}

impl Store {
    pub(crate) fn actor_workflow(&mut self, id: Uuid, key: &str) -> Result<ExternalWorkflow> {
        match execution_access::direct_principal(&self.db, &self.keys, key) {
            Ok(_) => return self.owner_actions(&id.to_string(), key, None),
            Err(Error::Unauthorized) => (),
            Err(error) => return Err(error),
        }
        let tx = self.db.transaction()?;
        let principal =
            integration_keys::authorize(&tx, &self.keys, integration_keys::Proof::Bearer(key))?;
        external_project_grants::project_grant_for(&tx, principal, agent_work::PROJECT)?
            .ok_or(Error::Unauthorized)?;
        let actor = integration_keys::actor_name(&tx, principal.integration)?;
        let issue = id.to_string();
        issues::require_project_issue(&tx, agent_work::PROJECT, &issue)?;
        let mut view = workflow_for_external(&tx, &issue, &actor)?;
        let route_decision = agent_work::actor_route(&tx, id, agent_work::PROJECT, &actor)?;
        if route_decision.is_none() {
            view.available_actions.clear();
        } else {
            gates::preflight(&tx, &issue, &mut view)?;
        }
        tx.commit()?;
        Ok(ExternalWorkflow {
            view,
            route_decision,
        })
    }

    pub(crate) fn owner_actions(
        &mut self,
        reference: &str,
        key: &str,
        selected: Option<&str>,
    ) -> Result<ExternalWorkflow> {
        let project = selected.unwrap_or(agent_work::PROJECT);
        let tx = self.db.transaction()?;
        let principal = execution_access::direct_principal(&tx, &self.keys, key)?;
        let issue = owner_workflow_issue(&tx, project, selected.is_some(), reference)?;
        let mut view = workflow(&tx, &issue, Actor::User)?;
        if project_archive::archived(&tx, project)? || restore::identity(&tx)?.is_some() {
            view.available_actions.clear();
        } else {
            if selected.is_some()
                && entry_is(&tx, &view, "active")?
                && direct_route_allows(&tx, view.issue_id, project, &principal)?
            {
                view = workflow_for_routed_user(&tx, &issue)?;
            }
            gates::preflight(&tx, &issue, &mut view)?;
        }
        tx.commit()?;
        Ok(ExternalWorkflow {
            view,
            route_decision: None,
        })
    }

    /// Authorize before observing a known issue. A sibling project's policy can be
    /// evaluated without a connected runner or a matching integration grant.
    pub(crate) fn observe_direct_issue_route(
        &mut self,
        reference: &str,
        key: &str,
        project: &str,
    ) -> Result<Option<(String, agent_routes::Evaluation)>> {
        let tx = self.db.transaction()?;
        execution_access::direct_principal(&tx, &self.keys, key)?;
        let issue = issues::resolve_project_path_issue(&tx, project, reference)?;
        if project_archive::archived(&tx, project)? || restore::identity(&tx)?.is_some() {
            return Ok(None);
        }
        let route =
            agent_routes::inspect(&tx, issue, project, agent_work::route_status(&tx, issue)?)?;
        if route != agent_routes::RouteView::Held(agent_routes::Hold::Pending) {
            return Ok(None);
        }
        Ok(Self::observe_destination(&tx, issue, project)?.map(|work| (project.to_owned(), work)))
    }

    pub(crate) fn direct_workflow_action(
        &mut self,
        reference: &str,
        key: &str,
        project: &str,
        action: &str,
        body: LifecycleAction,
    ) -> Result<WorkflowView> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let principal = execution_access::direct_principal(&tx, &self.keys, key)?;
        let issue = issues::resolve_project_path_issue(&tx, project, reference)?.to_string();
        restore::allow_work(&tx)?;
        project_archive::allow_write(&tx, project)?;
        let current = workflow(&tx, &issue, Actor::User)?;
        check_versions(&current, body.workflow_revision, body.base_version)?;
        let author = if entry_is(&tx, &current, "active")? {
            if !direct_route_allows(&tx, current.issue_id, project, &principal)? {
                return Err(Error::Conflict(
                    "issue is not currently routed to this user",
                ));
            }
            ActionAuthor::RoutedUser(principal.id())
        } else {
            // Explicit backlog and terminal actions use only the configured
            // user edges. Neither state is eligible for a route.
            if current.entry.as_ref().is_none() {
                return Err(Error::Conflict("issue has no approved workflow entry"));
            }
            ActionAuthor::User(principal.id())
        };
        let view = change_state(
            &tx,
            &issue,
            author,
            None,
            action,
            TakeAction {
                base_version: body.base_version,
                evidence_versions: body.evidence_versions,
            },
        )?;
        tx.commit()?;
        Ok(view)
    }

    pub(crate) fn actor_action(
        &mut self,
        id: Uuid,
        key: &str,
        action: &str,
        body: TakeClaimAction,
    ) -> Result<WorkflowView> {
        self.integration_action(
            agent_work::PROJECT,
            IntegrationIssue::Legacy(id),
            key,
            action,
            body,
        )
    }

    pub(crate) fn qualified_actor_workflow(
        &mut self,
        project: &str,
        reference: &str,
        key: &str,
    ) -> Result<QualifiedActorWorkflow> {
        let tx = self.db.transaction()?;
        let principal =
            integration_keys::authorize(&tx, &self.keys, integration_keys::Proof::Bearer(key))?;
        shunt::context::validate_id(project, "invalid project ID").map_err(Error::Invalid)?;
        if project == AUTO_PROJECT_ID {
            return Err(Error::Invalid("project ID auto is reserved"));
        }
        let scope = external_project_grants::project_grant_for(&tx, principal, project)?
            .ok_or(Error::Unauthorized)?;
        let actor = integration_keys::actor_name(&tx, principal.integration)?;
        let (id, route_decision) =
            require_routed_issue(&tx, project, reference, &actor, scope.grant.grant_id)?;
        let issue = id.to_string();
        let mut view = workflow_for_external(&tx, &issue, &actor)?;
        gates::preflight(&tx, &issue, &mut view)?;
        let pull_requests = gates::preflight_pull_requests(&tx, &issue, &view)?;
        tx.commit()?;
        Ok(QualifiedActorWorkflow {
            workflow: ExternalWorkflow {
                view,
                route_decision: Some(route_decision),
            },
            pull_requests,
        })
    }

    pub(crate) fn qualified_actor_action(
        &mut self,
        project: &str,
        reference: &str,
        key: &str,
        action: &str,
        body: TakeClaimAction,
    ) -> Result<WorkflowView> {
        self.integration_action(
            project,
            IntegrationIssue::Qualified(reference),
            key,
            action,
            body,
        )
    }

    fn integration_action(
        &mut self,
        project: &str,
        target: IntegrationIssue<'_>,
        key: &str,
        action: &str,
        body: TakeClaimAction,
    ) -> Result<WorkflowView> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let principal =
            integration_keys::authorize(&tx, &self.keys, integration_keys::Proof::Bearer(key))?;
        let actor = integration_keys::actor_name(&tx, principal.integration)?;
        let scope = external_project_grants::project_grant_for(&tx, principal, project)?
            .ok_or(Error::Unauthorized)?;
        restore::allow_work(&tx)?;
        let grant_id = scope.grant.grant_id;
        let (issue, legacy) = match target {
            IntegrationIssue::Qualified(reference) => {
                // Require the current route before returning any version or gate details.
                let (id, _) = require_routed_issue(&tx, project, reference, &actor, grant_id)?;
                (id.to_string(), false)
            }
            IntegrationIssue::Legacy(id) => {
                let issue = id.to_string();
                issues::require_project_issue(&tx, project, &issue)?;
                (issue, true)
            }
        };
        let current = workflow_for_external(&tx, &issue, &actor)?;
        check_versions(&current, body.workflow_revision, body.base_version)?;
        if legacy && !qualified_actor_route(&tx, &issue, project, &actor, grant_id)? {
            return Err(Error::Conflict(
                "stale or unauthorized route. GET the workflow again",
            ));
        }

        let result = change_state(
            &tx,
            &issue,
            ActionAuthor::QualifiedExternal {
                actor: &actor,
                project,
                grant_id,
                credential: scope.principal.credential,
            },
            None,
            action,
            TakeAction {
                base_version: body.base_version,
                evidence_versions: body.evidence_versions,
            },
        )?;
        tx.commit()?;
        Ok(result)
    }

    #[cfg(test)]
    pub(crate) fn move_issue<'a>(
        &mut self,
        key: &str,
        project: Option<&str>,
        id: impl Into<issues::OwnerIssueOperand<'a>>,
        body: DirectMove,
    ) -> Result<()> {
        self.move_issue_with_selectors(
            key,
            project,
            id,
            DirectMove {
                state: body.state.to_string(),
                workflow_id: body.workflow_id.map(|id| id.to_string()),
                base_version: body.base_version,
            },
        )
    }

    pub(crate) fn move_issue_with_selectors<'a>(
        &mut self,
        key: &str,
        project: Option<&str>,
        id: impl Into<issues::OwnerIssueOperand<'a>>,
        body: DirectMove<String, String>,
    ) -> Result<()> {
        let now = (self.clock)();
        let qualified = project.is_some();
        if !qualified {
            execution_access::direct_principal(&self.db, &self.keys, key)?;
            self.sweep_at(now)?;
        }
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let project_id = project.unwrap_or(agent_work::PROJECT);
        let mut registry_key = None;
        let in_deployment = crate::deployment::attached(&tx)?;
        let (actor, member_credential, member_key_through, external_credential, grant) =
            if execution_access::is_owner(&tx, &self.keys, key)? {
                if in_deployment {
                    let proof = execution_access::fingerprint(key).ok_or(Error::Unauthorized)?;
                    registry_key = Some(self.keys.member_locator(&proof).as_ref().to_vec());
                }
                ("user".to_owned(), None, None, None, None)
            } else {
                match member_keys::actor(&tx, &self.keys, key) {
                    Ok((member, credential)) if in_deployment => {
                        registry_key = Some(credential);
                        (member, None, None, None, None)
                    }
                    Ok((member, credential)) => {
                        let through: i64 = tx.query_row(
                            "SELECT coalesce(max(sequence),0) FROM member_key_events",
                            [],
                            |r| r.get(0),
                        )?;
                        (member, Some(credential), Some(through), None, None)
                    }
                    Err(Error::Unauthorized) if qualified => {
                        let principal = integration_keys::authorize(
                            &tx,
                            &self.keys,
                            integration_keys::Proof::Bearer(key),
                        )?;
                        let scope =
                            external_project_grants::project_grant_for(&tx, principal, project_id)?
                                .filter(|scope| {
                                    scope
                                        .grant
                                        .capabilities
                                        .contains(&crate::integration_grant::Capability::DirectMove)
                                })
                                .ok_or(Error::Unauthorized)?;
                        let name = integration_keys::actor_name(&tx, principal.integration)?;
                        (
                            format!("external:{name}"),
                            None,
                            None,
                            Some(principal.credential.to_string()),
                            Some(scope.grant.grant_id.to_string()),
                        )
                    }
                    Err(error) => return Err(error),
                }
            };
        let issue = id.into().resolve(&tx, project)?;
        issues::require_project_issue(&tx, project_id, &issue)?;
        restore::allow_work(&tx)?;
        project_archive::allow_write(&tx, project_id)?;
        let current = workflow(&tx, &issue, Actor::User)?;
        if current.version != body.base_version {
            return Err(Error::Conflict(shunt::protocol::STALE_ISSUE_MOVE));
        }
        let entry = current
            .entry
            .into_option()
            .ok_or(Error::Conflict("issue has no approved workflow entry"))?;
        let state_name = definitions::selector_name(&body.state)?.is_some();
        let workflow_name = body
            .workflow_id
            .as_deref()
            .map(definitions::selector_name)
            .transpose()?
            .flatten()
            .is_some();
        if external_credential.is_some() && (state_name || workflow_name) {
            use instance_configuration::{Authorization, Permission};
            Authorization::check(&tx, &self.keys, key, Permission::ReadWorkflows)?;
        }
        let target_workflow = body
            .workflow_id
            .as_deref()
            .map(|selector| definitions::resolve_workflow_selector(&tx, selector))
            .transpose()?
            .map(|id| id.to_string());
        let destination = if let Some(target) = target_workflow.as_deref() {
            definitions::resolve_state_selector(&tx, target, &body.state)?
        } else if state_name {
            let workflow_id: String = tx.query_row(
                "SELECT workflow_id FROM issues WHERE id=?",
                [&issue],
                |row| row.get(0),
            )?;
            definitions::resolve_state_selector(&tx, &workflow_id, &body.state)?
        } else {
            // A UUID selector does not consult a workflow head.
            parse_id(&body.state)?.to_string()
        };
        let (target_revision, source_kind, destination_kind) = tx
            .query_row(
                "SELECT h.revision,source.kind,target.kind FROM issues i JOIN active_workflow_heads h
                   ON h.id=coalesce(?2,i.workflow_id)
                 JOIN workflow_states source ON (source.revision,source.id)=(?3,i.workflow_state)
                 JOIN workflow_states target ON (target.revision,target.id)=(h.revision,?4)
                 WHERE i.id=?1 AND (i.workflow_id<>h.id OR i.workflow_state<>target.id)",
                params![
                    issue,
                    target_workflow,
                    current.workflow_revision,
                    destination
                ],
                |r| Ok((r.get::<_, u32>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
            )
            .optional()?
            .ok_or(Error::Conflict(
                "direct move requires a different existing destination state",
            ))?;
        let next = StateEntry {
            state: WorkflowStateId::from(destination),
            entry_version: current
                .version
                .checked_add(1)
                .ok_or(Error::Conflict("issue version exhausted"))?,
        };
        // Preserve the deadline-based outcome before looking for a live claim to revoke.
        // Qualified requests commit recovery only if the move succeeds.
        let recovered = qualified && recovery::expire(&tx, now)?;
        let claim: Option<String> = tx
            .query_row(
                "SELECT id FROM claims WHERE issue_id=? AND state_entry=? AND outcome IS NULL",
                params![issue, entry.entry_version],
                |row| row.get(0),
            )
            .optional()?;
        // Moving between terminal states does not change whether a blocker is complete.
        let dependents = if source_kind == "terminal" && destination_kind != "terminal" {
            Some(blockers::affected_rows(&tx, &issue)?)
        } else {
            None
        };
        write_entry(
            &tx,
            &issue,
            &entry,
            &next,
            body.base_version,
            current.workflow_revision,
            target_workflow.as_deref(),
        )?;
        tx.execute(
            "INSERT INTO activity(kind,issue_id,actor,workflow_state,issue_version,
                from_state,from_entry_version,workflow_revision)
             VALUES('issue_directly_moved',?,?,?,?,?,?,?)",
            params![
                issue,
                actor,
                next.state.as_str(),
                next.entry_version,
                entry.state.as_str(),
                entry.entry_version,
                target_revision,
            ],
        )?;
        let sequence = tx.last_insert_rowid();
        let registry_key_through = if registry_key.is_some() {
            Some(tx.query_row(
                "SELECT coalesce(max(sequence),0) FROM registry.deployment_user_key_events",
                [],
                |row| row.get::<_, i64>(0),
            )?)
        } else {
            None
        };
        tx.execute(
            "INSERT INTO direct_move_audit(sequence,issue_id,source_revision,revoked_claim,
                external_credential,external_grant,member_credential,member_key_through,
                deployment_credential,deployment_key_through)
             VALUES(?,?,?,?,?,?,?,?,?,?)",
            params![
                sequence,
                issue,
                current.workflow_revision,
                claim,
                external_credential,
                grant,
                member_credential,
                member_key_through,
                registry_key,
                registry_key_through
            ],
        )?;
        if let Some(claim) = claim {
            super::agent_controls::revoke_as(&tx, &claim, &actor)?;
        }
        record_state_change_effects(
            &tx,
            &issue,
            sequence,
            dependents,
            source_kind != "terminal" && destination_kind == "terminal",
            &destination_kind,
            // A reservation withdrawn by the state change is not a manual cancellation.
            "server",
        )?;
        tx.commit()?;
        self.dispatch_changed |= recovered;
        Ok(())
    }

    pub(crate) fn lifecycle_action(
        &mut self,
        id: Uuid,
        key: &str,
        action: &str,
        body: LifecycleAction,
    ) -> Result<WorkflowView> {
        self.owner_lifecycle_action(
            &id.to_string(),
            key,
            OwnerLifecycle::Configured,
            action,
            body,
        )
    }

    #[cfg(test)]
    pub(crate) fn activate_backlog(
        &mut self,
        id: Uuid,
        key: &str,
        project: Option<&str>,
        action: &str,
        body: LifecycleAction,
    ) -> Result<WorkflowView> {
        self.activate_backlog_reference(&id.to_string(), key, project, action, body)
    }

    pub(crate) fn activate_backlog_reference(
        &mut self,
        reference: &str,
        key: &str,
        project: Option<&str>,
        action: &str,
        body: LifecycleAction,
    ) -> Result<WorkflowView> {
        self.owner_lifecycle_action(
            reference,
            key,
            OwnerLifecycle::Backlog(project),
            action,
            body,
        )
    }

    fn owner_lifecycle_action(
        &mut self,
        reference: &str,
        key: &str,
        scope: OwnerLifecycle<'_>,
        action: &str,
        body: LifecycleAction,
    ) -> Result<WorkflowView> {
        let (project, principal) = scope.project(self, key)?;
        if matches!(scope, OwnerLifecycle::Configured) {
            self.sweep_at((self.clock)())?;
        }
        let tx = self.db.transaction()?;
        let scoped = matches!(scope, OwnerLifecycle::Backlog(Some(_)));
        let issue = owner_workflow_issue(&tx, project, scoped, reference)?;
        restore::allow_work(&tx)?;
        project_archive::allow_write(&tx, project)?;
        let current = workflow(&tx, &issue, Actor::User)?;
        check_versions(&current, body.workflow_revision, body.base_version)?;
        if !scope.permits_entry(&tx, &current)? {
            return Err(Error::Conflict("activation requires a backlog entry"));
        }
        let view = change_state(
            &tx,
            &issue,
            ActionAuthor::User(principal.id()),
            None,
            action,
            TakeAction {
                base_version: body.base_version,
                evidence_versions: body.evidence_versions,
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
        // An already expired claim keeps its actual deadline-based disposition.
        integration_keys::authorize(&self.db, &self.keys, integration_keys::Proof::Bearer(key))?;
        self.sweep_at((self.clock)())?;
        let tx = self.db.transaction()?;
        let principal =
            integration_keys::authorize(&tx, &self.keys, integration_keys::Proof::Bearer(key))?;
        let result = change_state(
            &tx,
            &id.to_string(),
            ActionAuthor::External {
                actor: &integration_keys::actor_name(&tx, principal.integration)?,
                credential: principal.credential,
            },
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

// A project grant alone does not let an integration act on a known issue.
// Resolve the reference in that project and require a fresh, actionable route.
pub(super) fn require_routed_issue(
    tx: &Transaction<'_>,
    project: &str,
    reference: &str,
    actor: &str,
    grant_id: Uuid,
) -> Result<(Uuid, Uuid)> {
    let issue = resolve_integration_issue(tx, project, reference)?;
    let decision = current_integration_route(tx, issue, project, actor, grant_id)?;
    Ok((issue, decision))
}

pub(super) fn resolve_integration_issue(
    tx: &Transaction<'_>,
    project: &str,
    reference: &str,
) -> Result<Uuid> {
    issues::resolve_project_path_issue(tx, project, reference).map_err(|err| {
        if matches!(err, Error::Missing) {
            Error::Unauthorized
        } else {
            err
        }
    })
}

pub(super) fn current_integration_route(
    tx: &Transaction<'_>,
    issue: Uuid,
    project: &str,
    actor: &str,
    grant_id: Uuid,
) -> Result<Uuid> {
    if !qualified_actor_route(tx, &issue.to_string(), project, actor, grant_id)? {
        return Err(Error::Unauthorized);
    }
    agent_work::actor_route(tx, issue, project, actor)?.ok_or(Error::Unauthorized)
}

fn qualified_actor_route(
    tx: &Transaction<'_>,
    issue: &str,
    project: &str,
    actor: &str,
    grant_id: Uuid,
) -> Result<bool> {
    Ok(tx.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM actor_route_projection route
             JOIN issues i ON i.id=route.issue_id
             WHERE route.issue_id=?1 AND route.project_id=?2 AND route.route_actor=?3
               AND route.grant_id=?4 AND i.strikes<?5
         )",
        params![
            issue,
            project,
            actor,
            grant_id.to_string(),
            STALL_LIMIT.get()
        ],
        |row| row.get(0),
    )?)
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
    workflow_as(db, issue, actor, None, false)
}

pub(super) fn workflow_for_external(
    db: &Connection,
    issue: &str,
    name: &str,
) -> Result<WorkflowView> {
    workflow_as(db, issue, Actor::External, Some(name), false)
}

fn workflow_for_routed_user(db: &Connection, issue: &str) -> Result<WorkflowView> {
    workflow_as(db, issue, Actor::User, None, true)
}

fn workflow_as(
    db: &Connection,
    issue: &str,
    actor: Actor,
    external_name: Option<&str>,
    routed_user: bool,
) -> Result<WorkflowView> {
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
             WHERE e.revision=?1 AND e.source=?2 AND
                ((?3 AND e.run) OR (?4 AND (e.actors_unrestricted OR EXISTS(
                       SELECT 1 FROM workflow_edge_external_actors allowed
                       WHERE (allowed.revision,allowed.edge_id,allowed.name)=(e.revision,e.id,?6)))) OR
                 (?5 AND e.user_action AND ((NOT ?7 AND source.kind IN ('backlog','terminal')
                   AND destination.kind='active') OR (?7 AND source.kind='active'))))
             ORDER BY e.action",
        )?
        .query_map(params![revision,state,actor == Actor::Run,actor == Actor::External,actor == Actor::User,external_name,routed_user], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let state = state.map(WorkflowStateId::from);
    Ok(WorkflowView {
        issue_id: parse_id(issue)?,
        version,
        workflow_revision: revision,
        available_actions,
        artifact_gates: Default::default(),
        effective_blockers: vec![],
        status,
        entry: state.zip(entry_version).map_or(
            WorkflowEntry::Absent {},
            |(state, entry_version)| {
                WorkflowEntry::Present(StateEntry {
                    state,
                    entry_version,
                })
            },
        ),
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
    let external;
    let (role, actor, author_run) = match author {
        ActionAuthor::Agent(run) => (Actor::Run, run, Some(run)),
        ActionAuthor::QualifiedExternal { actor, .. } => {
            external = format!("external:{actor}");
            (Actor::External, external.as_str(), None)
        }
        #[cfg(test)]
        ActionAuthor::External { actor, .. } => {
            external = format!("external:{actor}");
            (Actor::External, external.as_str(), None)
        }
        ActionAuthor::User(user) | ActionAuthor::RoutedUser(user) => (Actor::User, user, None),
    };
    let current = match author {
        ActionAuthor::RoutedUser(_) => workflow_for_routed_user(tx, issue)?,
        ActionAuthor::QualifiedExternal { actor, .. } => workflow_for_external(tx, issue, actor)?,
        #[cfg(test)]
        ActionAuthor::External { actor, .. } => workflow_for_external(tx, issue, actor)?,
        _ => workflow(tx, issue, role)?,
    };
    let entry = current
        .entry
        .as_ref()
        .ok_or(Error::Conflict("issue has no approved workflow entry"))?;
    let edge = if current.available_actions.iter().any(|id| id == action) {
        Some(tx.query_row(
            "SELECT e.destination,s.kind,e.id,source.kind
             FROM workflow_edges e JOIN workflow_states s ON (s.revision,s.id)=(e.revision,e.destination)
             JOIN workflow_states source ON (source.revision,source.id)=(e.revision,e.source)
             WHERE e.revision=? AND e.source=? AND e.action=?",
            params![current.workflow_revision, entry.state.as_str(),action],
            |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,
                     r.get::<_,String>(2)?,r.get::<_,String>(3)?)),
        )?)
    } else {
        None
    };
    let next = entry
        .transition(
            edge.as_ref()
                .map(|(to, _, _, _)| WorkflowStateId::from(to.clone())),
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
    let (_, destination_kind, edge, source_kind) =
        edge.ok_or(Error::Invalid("missing workflow edge"))?;
    if body.evidence_versions.len() > MAX_REQUIREMENTS {
        return Err(Error::Invalid("too many observed artifact versions"));
    }
    let required = gates::requirements(tx, current.workflow_revision, &edge)?;
    let checks = gates::evaluate(tx, issue, entry.entry_version, current.version, required)?;
    let evidence = checks.iter().map(gates::pin).collect::<Option<Vec<_>>>();
    let Some(evidence) = evidence else {
        return Err(Error::ArtifactGates(checks));
    };
    if !evidence
        .iter()
        .map(|(id, _)| *id)
        .eq(body.evidence_versions)
    {
        return Err(Error::ArtifactGates(checks));
    }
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
        None,
    )?;
    let (route_actor, route_project, route_grant, credential) = match author {
        ActionAuthor::QualifiedExternal {
            actor,
            project,
            grant_id,
            credential,
        } => (
            Some(actor),
            Some(project),
            Some(grant_id.to_string()),
            Some(credential.to_string()),
        ),
        #[cfg(test)]
        ActionAuthor::External { credential, .. } => {
            (None, None, None, Some(credential.to_string()))
        }
        _ => (None, None, None, None),
    };
    tx.execute(
        "INSERT INTO activity(kind,issue_id,actor,run_id,claim_id,workflow_state,issue_version,
            action,from_state,from_entry_version,workflow_revision,route_actor,route_project_id,route_grant_id,external_credential_id)
        VALUES('issue_transitioned',?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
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
            current.workflow_revision,
            route_actor,
            route_project,
            route_grant,
            credential,
        ],
    )?;
    let sequence = tx.last_insert_rowid();
    if claim.is_none() {
        agents::revoke_issue(tx, issue)?;
    }
    for (position, (id, kind)) in evidence.into_iter().enumerate() {
        let id = id.to_string();
        let file = kind.is_blob();
        tx.execute(
            "INSERT INTO transition_evidence(sequence,position,issue,file_id,folder_id) VALUES(?,?,?,?,?)",
            params![sequence, position, issue, file.then_some(&id), (!file).then_some(&id)],
        )?;
    }
    record_state_change_effects(
        tx,
        issue,
        sequence,
        dependents,
        destination_kind == "terminal",
        &destination_kind,
        actor,
    )?;
    let mut result = workflow(tx, issue, role)?;
    // The old route was withdrawn by the state write. An integration
    // must inspect the new route before it can take another action.
    if role == Actor::External || matches!(author, ActionAuthor::RoutedUser(_)) {
        result.available_actions.clear();
    }
    Ok(result)
}

fn record_state_change_effects(
    tx: &Transaction<'_>,
    issue: &str,
    sequence: i64,
    reopened: Option<BTreeMap<String, Vec<blockers::Blocker>>>,
    completes: bool,
    destination_kind: &str,
    cancellation_actor: &str,
) -> Result<()> {
    if let Some(before) = reopened {
        blockers::reopened(tx, sequence, before)?;
    }
    if completes {
        blockers::completed(tx, sequence, issue)?;
    }
    if destination_kind != "active"
        && let Some(run) = recovery::cancel_before_start(tx, issue)?
    {
        pending_cancel::record_cancellation(tx, cancellation_actor, issue, &run)?;
    }
    Ok(())
}

fn write_entry(
    tx: &Transaction<'_>,
    issue: &str,
    entry: &StateEntry,
    next: &StateEntry,
    base_version: i64,
    workflow_revision: u32,
    target_workflow: Option<&str>,
) -> Result<()> {
    let changed = tx.execute(
        "UPDATE issues SET version=?1,workflow_state=?2,state_entry_version=?1,
                workflow_id=coalesce(?8,workflow_id)
         WHERE id=?3 AND version=?4 AND workflow_state=?5 AND state_entry_version=?6
         AND EXISTS(SELECT 1 FROM workflow_heads h WHERE h.id=issues.workflow_id AND h.revision=?7)",
        params![
            next.entry_version,
            next.state.as_str(),
            issue,
            base_version,
            entry.state.as_str(),
            entry.entry_version,
            workflow_revision,
            target_workflow
        ],
    )?;
    if changed != 1 {
        return Err(Error::Conflict("workflow changed; GET the workflow again"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::recovery_tests::{Fixture, issue};
    use super::*;

    #[test]
    fn direct_reopen_to_backlog_settles_pending_dependent_reservation() -> anyhow::Result<()> {
        use super::super::recovery_tests::claim;

        let fixture = Fixture::new();
        let mut store = fixture.open();
        let owner = "test-user";
        let prerequisite = issue(&mut store);
        let dependent = store
            .create(
                owner,
                None,
                CreateIssue {
                    workflow_id: None,
                    request_id: Uuid::new_v4(),
                    title: "Wait for the prerequisite".into(),
                    description: None,
                    blocked_by: [prerequisite.to_string()].into(),
                    blocks: Default::default(),
                    parent: None,
                    duplicate_of: None,
                },
            )?
            .issue_id;
        let prerequisite_version = store.db.query_row(
            "SELECT version FROM issues WHERE id=?",
            [prerequisite.to_string()],
            |r| r.get(0),
        )?;
        let backlog = Uuid::new_v4();
        let workflow_id = Uuid::new_v4();
        store.create_workflow(
            owner,
            &serde_json::to_vec(&json!({
                "id":workflow_id,"name":"Backlog destination","initial_state_id":backlog,
                "states":[{"id":backlog,"name":"Backlog","category":"backlog","position":0}],
                "transitions":[]
            }))?,
        )?;
        store.move_issue(
            owner,
            Some(agent_work::PROJECT),
            prerequisite,
            DirectMove {
                state: Uuid::parse_str(WorkflowStateId::DONE.as_str())?,
                workflow_id: None,
                base_version: prerequisite_version,
            },
        )?;
        let pending = claim(&mut store);
        let (reserved_issue, execution, pending_version): (String, Option<String>, i64) =
            store.db.query_row(
                "SELECT r.issue_id,r.execution_id,i.version FROM runs r
                 JOIN issues i ON i.id=r.issue_id WHERE r.id=?",
                [pending.run_id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
        assert_eq!((reserved_issue, execution), (dependent.to_string(), None));

        store.move_issue(
            owner,
            Some(agent_work::PROJECT),
            prerequisite,
            DirectMove {
                state: backlog,
                workflow_id: Some(workflow_id),
                base_version: prerequisite_version + 1,
            },
        )?;
        let record: (String, String, String, i64) = store.db.query_row(
            "SELECT r.recovery,a.kind,related.kind,related.issue_version
             FROM runs r JOIN activity a ON a.sequence=r.settlement_sequence
             JOIN activity_related related ON (related.sequence,related.issue_id,related.run_id)=(a.sequence,r.issue_id,r.id)
             WHERE r.id=? AND a.issue_id=?",
            params![pending.run_id.to_string(),prerequisite.to_string()],
            |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)),
        )?;
        assert_eq!(
            record,
            (
                "blocked_before_start".into(),
                "issue_directly_moved".into(),
                "blocker_reopened".into(),
                pending_version + 1
            )
        );
        assert!(
            store
                .start(
                    pending.run_id,
                    &pending.run_key,
                    Start {
                        execution_id: Uuid::new_v4()
                    }
                )
                .is_err()
        );
        crate::backup::validate(&store.db, &crate::store::schema_reference()?)?;
        Ok(())
    }

    #[test]
    fn denied_qualified_transition_leaves_due_work_and_parked_issue_unchanged() -> anyhow::Result<()>
    {
        const USER: &str = "test-user";
        const EXTERNAL: &str = "sk-she-test";

        let fixture = Fixture::new();
        let mut store = fixture.open();
        let workflow = definitions::STARTER_WORKFLOW;
        let run = store.register_agent(
            "test-runner",
            Uuid::new_v4(),
            (
                agent_work::PROJECT,
                &workflow.to_string(),
                WorkflowStateId::IMPLEMENT.as_str(),
            ),
            "local",
            |_| Ok(()),
        )?;
        store.owner_create_project(
            USER,
            crate::project_pause::CreateProject {
                id: "ops".into(),
                name: "Operations".into(),
                workflow_id: workflow,
                workflow_revision: WORKFLOW_REVISION,
            },
        )?;
        let issue = store
            .create_in_project(
                "ops",
                CreateIssue {
                    workflow_id: None,
                    title: "parked sibling".into(),
                    description: None,
                    request_id: Uuid::new_v4(),

                    blocked_by: Default::default(),
                    blocks: Default::default(),
                    parent: None,
                    duplicate_of: None,
                },
            )?
            .issue_id;
        store.fixture_set_external_project_grant(
            USER,
            0,
            external_project_grants::GrantRequest::All,
        )?;
        store.install_destination(
            USER,
            ReplacePolicy {
                base_revision: 1,
                source: r#"package shunt.routing
destination := {"kind":"external_actor","actor":"tracer"}"#
                    .into(),
            },
        )?;
        let work = store.next_destination("ops")?.unwrap().evaluate().unwrap();
        store.publish_destination("ops", work)?;
        store.db.execute(
            "UPDATE issues SET strikes=? WHERE id=?",
            params![STALL_LIMIT.get(), issue.to_string()],
        )?;
        fixture.at(recovery::GRACE + 1);
        let before = activity::high_water(&store.db)?;
        assert!(matches!(
            store.qualified_actor_action(
                "ops",
                &issue.to_string(),
                EXTERNAL,
                "complete",
                TakeClaimAction {
                    base_version: 1,
                    workflow_revision: WORKFLOW_REVISION,
                    evidence_versions: Vec::new(),
                }
            ),
            Err(Error::Unauthorized)
        ));
        assert_eq!(activity::high_water(&store.db)?, before);
        let pending: bool = store.db.query_row(
            "SELECT recovery IS NULL FROM runs WHERE id=?",
            [run.to_string()],
            |row| row.get(0),
        )?;
        assert!(pending);
        Ok(())
    }

    #[test]
    fn integration_action_without_route_observation_uses_current_recipient() -> anyhow::Result<()> {
        const USER: &str = "test-user";
        const EXTERNAL: &str = "sk-she-test";

        let fixture = Fixture::new();
        let mut store = fixture.open();
        store.fixture_grant_default_actor("test-user").unwrap();
        let id = issue(&mut store);
        let route_to = |store: &mut Store, base_revision, actor: &str| -> anyhow::Result<()> {
            store.install_destination(
                USER,
                ReplacePolicy {
                    base_revision,
                    source: format!(
                        "package shunt.routing\ndestination := {{\"kind\":\"external_actor\",\"actor\":\"{actor}\"}}"
                    ),
                },
            )?;
            let work = store
                .next_destination(agent_work::PROJECT)?
                .expect("issue needs a destination");
            store.publish_destination(agent_work::PROJECT, work.evaluate().unwrap())?;
            Ok(())
        };
        route_to(&mut store, 1, "tracer")?;
        let observed = store.actor_workflow(id, EXTERNAL)?;
        let original_route = observed.route_decision.expect("issue routed to tracer");
        let change = || TakeClaimAction {
            base_version: observed.view.version,
            workflow_revision: observed.view.workflow_revision,
            evidence_versions: vec![],
        };

        route_to(&mut store, 2, "other")?;
        let before_denial = activity::high_water(&store.db)?;
        assert!(matches!(
            store.actor_action(id, EXTERNAL, "complete", change()),
            Err(Error::Conflict(
                "stale or unauthorized route. GET the workflow again"
            ))
        ));
        assert_eq!(activity::high_water(&store.db)?, before_denial);

        route_to(&mut store, 3, "tracer")?;
        let current = store.actor_workflow(id, EXTERNAL)?;
        assert!(current.route_decision.is_some());
        assert_ne!(current.route_decision, Some(original_route));
        assert_eq!(current.view.version, observed.view.version);
        assert_eq!(
            current.view.workflow_revision,
            observed.view.workflow_revision
        );
        let before_denials = activity::high_water(&store.db)?;
        assert!(matches!(
            store.actor_action(id, USER, "complete", change()),
            Err(Error::Unauthorized)
        ));
        assert!(matches!(
            store.actor_action(id, "sk-she-unconfigured", "complete", change()),
            Err(Error::Unauthorized)
        ));
        assert!(matches!(
            store.actor_action(
                id,
                EXTERNAL,
                "complete",
                TakeClaimAction {
                    base_version: observed.view.version - 1,
                    ..change()
                }
            ),
            Err(Error::Conflict(
                "stale base_version. GET the workflow again"
            ))
        ));
        assert!(matches!(
            store.actor_action(
                id,
                EXTERNAL,
                "complete",
                TakeClaimAction {
                    workflow_revision: observed.view.workflow_revision + 1,
                    ..change()
                }
            ),
            Err(Error::Conflict(
                "stale workflow_revision. GET the workflow again"
            ))
        ));
        assert!(matches!(
            store.actor_action(
                id,
                EXTERNAL,
                "complete",
                TakeClaimAction {
                    evidence_versions: vec![Uuid::new_v4()],
                    ..change()
                }
            ),
            Err(Error::ArtifactGates(_))
        ));
        assert_eq!(activity::high_water(&store.db)?, before_denials);

        let result = store.actor_action(id, EXTERNAL, "complete", change())?;
        assert_eq!(result.version, observed.view.version + 1);
        assert_eq!(
            result.entry.into_option().unwrap().state,
            WorkflowStateId::DONE
        );
        let after_action = activity::high_water(&store.db)?;
        assert!(matches!(
            store.actor_action(id, EXTERNAL, "complete", change()),
            Err(Error::Conflict(
                "stale base_version. GET the workflow again"
            ))
        ));
        assert_eq!(activity::high_water(&store.db)?, after_action);
        Ok(())
    }

    #[test]
    fn issue_workflow_inspect_and_take_require_the_configured_project() -> anyhow::Result<()> {
        const USER: &str = "test-user";
        const EXTERNAL: &str = "sk-she-test";

        let fixture = Fixture::new();
        let mut store = fixture.open();
        store.fixture_grant_default_actor("test-user").unwrap();
        let local = issue(&mut store);
        let sibling = Uuid::new_v4();
        store.db.execute(
            "INSERT INTO projects(id,name,default_workflow_id)
             SELECT 'sibling','sibling',default_workflow_id FROM configured_project JOIN projects USING(id)",
            [],
        )?;
        store.db.execute(
            "INSERT INTO issues(number,id,task,project_id) VALUES(1,?,'fixture','sibling')",
            [sibling.to_string()],
        )?;

        for key in [USER, EXTERNAL] {
            let view = store.actor_workflow(local, key)?;
            assert_eq!(view.view.issue_id, local);
            for outside in [sibling, Uuid::nil()] {
                assert!(matches!(
                    store.actor_workflow(outside, key),
                    Err(Error::Missing)
                ));
            }
        }

        let routed = || TakeClaimAction {
            base_version: 1,
            workflow_revision: WORKFLOW_REVISION,
            evidence_versions: vec![],
        };
        let lifecycle = || LifecycleAction {
            base_version: 1,
            workflow_revision: WORKFLOW_REVISION,
            evidence_versions: vec![],
        };
        let before = activity::high_water(&store.db)?;
        for outside in [sibling, Uuid::nil()] {
            assert!(matches!(
                store.actor_action(outside, EXTERNAL, "complete", routed()),
                Err(Error::Missing)
            ));
            assert!(matches!(
                store.lifecycle_action(outside, USER, "reopen", lifecycle()),
                Err(Error::Missing)
            ));
        }
        assert!(matches!(
            store.actor_action(local, USER, "complete", routed()),
            Err(Error::Unauthorized)
        ));
        assert!(matches!(
            store.lifecycle_action(local, EXTERNAL, "reopen", lifecycle()),
            Err(Error::Unauthorized)
        ));

        store.db.execute(
            "UPDATE restore_control SET restore_id=?",
            [Uuid::new_v4().to_string()],
        )?;
        // A hold invalidates all integration credentials before issue lookup.
        for outside in [sibling, Uuid::nil()] {
            assert!(matches!(
                store.actor_action(outside, EXTERNAL, "complete", routed()),
                Err(Error::Unauthorized)
            ));
            assert!(matches!(
                store.lifecycle_action(outside, USER, "reopen", lifecycle()),
                Err(Error::Missing)
            ));
        }
        assert!(matches!(
            store.actor_action(local, EXTERNAL, "complete", routed()),
            Err(Error::Unauthorized)
        ));
        assert!(matches!(
            store.lifecycle_action(local, USER, "reopen", lifecycle()),
            Err(Error::Conflict("dispatch held after restore"))
        ));
        assert_eq!(activity::high_water(&store.db)?, before);
        Ok(())
    }
}
