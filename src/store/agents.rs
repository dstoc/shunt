//! Transactions shared by the agent launch and claim entry points.
use super::*;
use rusqlite::TransactionBehavior;
use shunt::claim_lifecycle::{Claim, ClaimEnd, ClaimOutcome, StrikeChange};
use shunt::context::{
    ContextSource, LaunchBounds, LaunchContextOutcome, ResolvedLaunchContext, ResolvedRepository,
};

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct AgentLaunch<R = Option<Repository>> {
    pub repository: R,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_context: Option<RepositoryContext>,
    pub model: String,
    pub effort: String,
    pub guidance: String,
    pub workflow_revision: u32,
    pub admitted_at: Option<i64>,
}

#[derive(serde::Serialize, serde::Deserialize, ts_rs::TS)]
pub(crate) struct RepositoryContext {
    pub source: ContextSource,
    pub checkout_dir: String,
}

#[derive(serde::Serialize, ts_rs::TS)]
pub(crate) struct AgentHistory {
    run_id: Uuid,
    project_id: String,
    workflow: String,
    workflow_revision: u32,
    state: String,
    activity_cutoff: Option<i64>,
    phase: &'static str,
    launch_context: Option<ResolvedLaunchContext>,
    admitted_at: Option<i64>,
    repository: Option<Repository>,
    repository_context: Option<RepositoryContext>,
    runner: String,
    model: String,
    effort: String,
    usage_scope: &'static str,
    claims: Vec<HistoryClaim>,
    logs: Vec<LogChunk>,
    settlement: Option<Receipt>,
    recovery: Option<String>,
    stop_pending: bool,
    settlement_sequence: Option<i64>,
}

#[derive(serde::Serialize, ts_rs::TS)]
struct HistoryClaim {
    id: String,
    issue_id: String,
    state_entry: i64,
    outcome: Option<String>,
    handoff: Option<Handoff>,
}

impl AgentLaunch {
    fn with_repository(self, repository: Repository) -> AgentLaunch<Repository> {
        AgentLaunch {
            repository,
            repository_context: self.repository_context,
            model: self.model,
            effort: self.effort,
            guidance: self.guidance,
            workflow_revision: self.workflow_revision,
            admitted_at: self.admitted_at,
        }
    }

    pub(crate) fn check_reported_checkout(&self, process: &ProcessResult) -> Result<()> {
        let revision = match process {
            ProcessResult::Exited { revision, .. } | ProcessResult::Interrupted { revision } => {
                Some(revision.as_str())
            }
            ProcessResult::LaunchFailed { revision, .. } => revision.as_deref(),
        };
        let repository = self.repository.as_ref().ok_or(Error::InvalidActivity)?;
        if self.repository_context.is_some()
            && revision.is_some_and(|revision| revision != repository.commit)
        {
            return Err(Error::Invalid(
                "reported checkout revision differs from frozen commit",
            ));
        }
        Ok(())
    }
}

pub(crate) const REPOSITORY_DECLARATION_REQUIRED: &str =
    "launch requires one project-scoped local repository with an explicit reference";
const REPOSITORY_LOOKUP_FAILED: &str = "declared local repository or reference is unavailable";

pub(crate) enum Admission {
    Replay(i64),
    Pending(Box<AdmissionPlan>),
}

pub(crate) struct AdmissionPlan {
    pub(super) run: Uuid,
    execution: Uuid,
    // The pending run row already pins the launch and its reservation.
    repository: Option<ResolvedRepository>,
}

impl AdmissionPlan {
    pub(crate) fn needs_lookup(&self) -> bool {
        self.repository.is_some()
    }

    pub(crate) fn resolve_repository(&self) -> Result<Option<Repository>> {
        let Some(entry) = &self.repository else {
            return Ok(None);
        };
        let reference = entry
            .repository
            .reference
            .as_ref()
            .ok_or(Error::InvalidActivity)?;
        Repository::local_context((&entry.repository.source).into(), reference.clone())
            .map(Some)
            .map_err(|_| Error::Conflict(REPOSITORY_LOOKUP_FAILED))
    }
}

fn pending_admission(
    db: &Connection,
    id: &str,
    seed: &str,
    execution: Uuid,
) -> Result<(Option<i64>, String)> {
    let (old, cutoff, stored): (Option<String>, Option<i64>, String) = db
        .query_row(
            "SELECT execution_id,agent_activity_cutoff,launch FROM runs
         WHERE id=? AND issue_id IS NULL AND seed_id=? AND recovery IS NULL AND finish IS NULL",
            params![id, seed],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?
        .ok_or(Error::Unauthorized)?;
    if let Some(old) = old {
        if old != execution.to_string() {
            return Err(Error::Unauthorized);
        }
        return Ok((Some(cutoff.ok_or(Error::InvalidActivity)?), stored));
    }
    Ok((None, stored))
}

fn local_repository(context: &ResolvedLaunchContext) -> Result<Option<&ResolvedRepository>> {
    match context.repositories.as_slice() {
        [] if context.project_id == agent_work::PROJECT => Ok(None),
        [entry]
            if entry.source.scope.as_ids().0 == Some(context.project_id.as_str())
                && Path::new(&entry.repository.source).is_absolute()
                && entry.repository.reference.is_some() =>
        {
            Ok(Some(entry))
        }
        _ => Err(Error::Conflict(REPOSITORY_DECLARATION_REQUIRED)),
    }
}

// Reuse launch precedence and repository validation without decoding other
// context kinds or probing Git during offer selection.
pub(super) fn sibling_repository_declaration(
    db: &Connection,
    project: &str,
    state: &str,
    cutoff: i64,
) -> Result<Option<ResolvedRepository>> {
    let LaunchContextOutcome::Resolved(resolved) =
        context::resolve_repository_context(db, project, parse_id(state)?, cutoff)?
    else {
        return Ok(None);
    };
    Ok(local_repository(&resolved).ok().flatten().cloned())
}

fn matches_repository(entry: &ResolvedRepository, repository: &Repository) -> bool {
    repository.path == Path::new(&entry.repository.source)
        && entry.repository.reference.as_deref() == Some(&repository.revision)
        && repository.valid_frozen_commit()
}

pub(crate) fn verify_repository_context(
    db: &Connection,
    run: &str,
    launch: &AgentLaunch,
    cutoff: Option<i64>,
    pre_start_high_water: Option<i64>,
) -> anyhow::Result<()> {
    let context = pre_start_high_water
        .or(cutoff)
        .map(|cutoff| resolve_inputs(db, run, launch, cutoff))
        .transpose()?;
    let declared = context
        .as_ref()
        .map(local_repository)
        .transpose()?
        .flatten();
    if declared.is_some() || launch.repository_context.is_some() {
        anyhow::ensure!(
            pre_start_high_water.is_some() && pre_start_high_water == cutoff,
            "inconsistent frozen repository activity cutoff"
        );
    }
    let (project, _) = agent_scope(db, run)?;
    let valid = match (declared, &launch.repository_context, &launch.repository) {
        (None, None, Some(_)) => project == agent_work::PROJECT,
        (None, None, None) => project != agent_work::PROJECT && launch.admitted_at.is_none(),
        (Some(entry), Some(frozen), Some(repository)) => {
            frozen.source == entry.source
                && frozen.checkout_dir == entry.repository.checkout_dir
                && matches_repository(entry, repository)
        }
        _ => false,
    };
    anyhow::ensure!(valid, "inconsistent frozen repository context");
    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct AgentInputs {
    pub launch: AgentLaunch<Repository>,
    pub activity_cutoff: i64,
    pub context: ResolvedLaunchContext,
}

fn has_sibling_runs(db: &Connection) -> anyhow::Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM runs r WHERE r.issue_id IS NULL AND NOT EXISTS (
                 SELECT 1 FROM configured_project p WHERE p.id=r.agent_project
             )
         )",
        [],
        |row| row.get(0),
    )?)
}

pub(crate) fn verify_handoff_selectors(db: &Connection) -> anyhow::Result<()> {
    // Exact issue handoff replay must select at most one durable receipt.
    let unique: bool = db.query_row(
        "SELECT NOT EXISTS (
             SELECT 1 FROM claim_handoffs h JOIN claims c ON c.id=h.claim_id
             GROUP BY c.run_id,c.issue_id,h.base_version HAVING count(*)>1
         )",
        [],
        |row| row.get(0),
    )?;
    anyhow::ensure!(unique, "ambiguous handoff receipt history");
    Ok(())
}

pub(super) fn verify_startup_project_scope(db: &Connection) -> anyhow::Result<()> {
    if has_sibling_runs(db)? {
        crate::backup::verify_persisted_runs(db)?;
    } else {
        verify_handoff_selectors(db)?;
    }
    let consistent: bool = db.query_row(
        "SELECT NOT EXISTS (
             SELECT 1 FROM claims c
             LEFT JOIN runs r ON r.id=c.run_id
             LEFT JOIN issues i ON i.id=c.issue_id
             WHERE c.outcome IS NULL AND
                 (r.agent_project IS NULL OR r.agent_project IS NOT i.project_id)
         )",
        [],
        |row| row.get(0),
    )?;
    anyhow::ensure!(consistent, "live claim issue lies outside its run project");
    Ok(())
}

pub(super) fn agent_scope(db: &Connection, run: &str) -> Result<(String, Uuid)> {
    let (project, state): (String, String) = db.query_row(
        "SELECT agent_project,agent_state FROM runs WHERE id=?",
        [run],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok((project, parse_id(&state)?))
}

fn resolve_inputs(
    db: &Connection,
    run: &str,
    launch: &AgentLaunch,
    cutoff: i64,
) -> Result<ResolvedLaunchContext> {
    let (project_id, state_id) = agent_scope(db, run)?;
    match resolve_context_at(db, project_id, state_id, cutoff, launch.guidance.clone())? {
        LaunchContextOutcome::Held(_) => Err(Error::Conflict(
            "required launch context exceeds its supported bounds",
        )),
        LaunchContextOutcome::Resolved(resolved) => Ok(resolved),
    }
}

fn resolve_context_at(
    db: &Connection,
    project_id: String,
    state_id: Uuid,
    cutoff: i64,
    base_instructions: String,
) -> Result<LaunchContextOutcome> {
    context::resolve_launch_context(
        db,
        &context::LaunchContextQuery {
            project_id,
            state_id,
            activity_sequence: cutoff,
            base_instructions,
            bounds: LaunchBounds::default(),
        },
    )
}

pub(crate) struct ClaimPickup<'a> {
    pub request: ClaimRequest,
    pub project: &'a str,
    pub workflow: &'a str,
    pub workflow_revision: i64,
    pub state: &'a str,
    pub policy_revision: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClaimRequest {
    pub request: Uuid,
    pub issue: Uuid,
    pub version: i64,
}

#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, ts_rs::TS)]
pub(crate) struct ActionReceipt {
    state: String,
    version: i64,
}

impl Store {
    pub(super) fn sibling_repository_hold(
        &self,
        db: &Connection,
        project: &str,
        state: &str,
    ) -> Result<Option<&'static str>> {
        let Some(entry) =
            sibling_repository_declaration(db, project, state, activity::high_water(db)?)?
        else {
            return Ok(Some("repository_declaration_required"));
        };
        let Some((id, source)) = &self.repository_lookup_failure else {
            return Ok(None);
        };
        if source != &entry.source {
            return Ok(None);
        }
        let pending: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE id=? AND agent_project=? AND agent_state=?
                AND execution_id IS NULL AND recovery IS NULL AND finish IS NULL)",
            params![id.to_string(), project, state],
            |row| row.get(0),
        )?;
        Ok(pending.then_some("repository_unavailable"))
    }

    // The caller supplies the landed, transactional pickup check. No transport
    // route may register an agent without it.
    pub(super) fn register_agent(
        &mut self,
        key: &str,
        request: Uuid,
        (project, workflow, state): (&str, &str, &str),
        group: &str,
        pickup: impl FnOnce((&Transaction<'_>, &str)) -> Result<()>,
    ) -> Result<Uuid> {
        self.runner(key)?;
        let now = (self.clock)();
        self.sweep_at(now)?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let previous = tx
            .query_row(
                "SELECT id, agent_workflow=?2 AND agent_state=?3 AND agent_project=?6,
                    recovery IS NULL AND finish IS NULL
             FROM runs WHERE runner=?4 AND agent_launch_request=?1 AND seed_id=?5",
                params![
                    request.to_string(),
                    workflow,
                    state,
                    RUNNER_ID,
                    self.keys.fingerprint(),
                    project
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, bool>(1)?,
                        row.get::<_, bool>(2)?,
                    ))
                },
            )
            .optional()?;
        if let Some((id, exact, live)) = previous {
            return if exact && live {
                parse_id(&id)
            } else {
                Err(Error::Conflict(
                    "launch request changed or is no longer live",
                ))
            };
        }
        restore::allow_work(&tx)?;
        let workflow_revision = tx
            .query_row(
                "SELECT revision FROM current_workflow_states
                 WHERE workflow_id=? AND id=? AND kind='active'",
                params![workflow, state],
                |row| row.get::<_, u32>(0),
            )
            .optional()?
            .ok_or(Error::Conflict("agent requires an active workflow state"))?;
        pickup((&tx, project))?;
        let available: bool = tx.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM runs WHERE runner=? AND
                ((recovery IS NULL AND finish IS NULL) OR stop_pending=1))",
            [RUNNER_ID],
            |row| row.get(0),
        )?;
        if !available {
            return Err(Error::Conflict("runner slot is occupied"));
        }
        let repository = if project == agent_work::PROJECT {
            Some(
                self.repository
                    .as_ref()
                    .map_err(|_| Error::Conflict("repository unavailable"))?
                    .clone(),
            )
        } else {
            None
        };
        let id = Uuid::new_v4();
        let launch = serde_json::to_string(&AgentLaunch {
            repository,
            repository_context: None,
            model: FIXED_CHOICE.model.into(),
            effort: FIXED_CHOICE.effort.into(),
            guidance: self.guidance.clone(),
            workflow_revision,
            admitted_at: None,
        })?;
        tx.execute(
            "INSERT INTO runs(id,runner,seed_id,launch,assignment_deadline,agent_launch_request,agent_workflow,agent_state,agent_project,capacity_group)
             VALUES(?,?,?,?,?,?,?,?,?,?)",
            params![id.to_string(), RUNNER_ID, self.keys.fingerprint(), launch, now + recovery::GRACE,
                request.to_string(), workflow, state, project, group],
        )?;
        run_event(&tx, "agent_registered", RUNNER_ID, &id.to_string())?;
        tx.commit()?;
        Ok(id)
    }

    pub(crate) fn plan_registered_admission(
        &mut self,
        run: Uuid,
        key: &str,
        execution: Uuid,
    ) -> Result<Admission> {
        let connection = self.connection.clone();
        self.plan_agent_admission(run, key, execution, |db, id| {
            agent_work::allow_declared_scope(db, &connection, id)
        })
    }

    fn plan_agent_admission(
        &mut self,
        run: Uuid,
        key: &str,
        execution: Uuid,
        check_fresh: impl FnOnce(&Connection, &str) -> Result<()>,
    ) -> Result<Admission> {
        if !self.keys.valid_run(run, key) {
            return Err(Error::Unauthorized);
        }
        self.sweep_at((self.clock)())?;
        let id = run.to_string();
        let (cutoff, stored) =
            pending_admission(&self.db, &id, self.keys.fingerprint(), execution)?;
        if let Some(cutoff) = cutoff {
            return Ok(Admission::Replay(cutoff));
        }
        restore::allow_work(&self.db)?;
        check_fresh(&self.db, &id)?;
        let launch = serde_json::from_str(&stored)?;
        let context = resolve_inputs(&self.db, &id, &launch, activity::high_water(&self.db)?)?;
        Ok(Admission::Pending(Box::new(AdmissionPlan {
            run,
            execution,
            repository: local_repository(&context)?.cloned(),
        })))
    }

    pub(super) fn finish_agent_admission(
        &mut self,
        plan: AdmissionPlan,
        key: &str,
        repository: Result<Option<Repository>>,
        check: impl FnOnce(&Transaction<'_>) -> Result<()>,
    ) -> Result<i64> {
        if !self.keys.valid_run(plan.run, key) {
            return Err(Error::Unauthorized);
        }
        let now = (self.clock)();
        self.sweep_at(now)?;
        let id = plan.run.to_string();
        let seed = self.keys.fingerprint();
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Return a concurrent exact admission before interpreting its rival lookup.
        let (cutoff, stored) = pending_admission(&tx, &id, seed, plan.execution)?;
        if let Some(cutoff) = cutoff {
            return Ok(cutoff);
        }
        restore::allow_work(&tx)?;
        let mut launch: AgentLaunch = serde_json::from_str(&stored)?;
        let current_scope: bool = tx.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM runs r JOIN projects p ON p.id=r.agent_project
                JOIN current_workflow_states s ON (s.workflow_id,s.id)=(r.agent_workflow,r.agent_state)
                WHERE r.id=? AND r.recovery IS NULL AND r.finish IS NULL AND r.execution_id IS NULL
                   AND s.revision=? AND s.kind='active'
            )",
            params![id, launch.workflow_revision],
            |row| row.get(0),
        )?;
        if !current_scope {
            return Err(Error::Conflict("registered workflow definition changed"));
        }
        check(&tx)?;
        let cutoff = activity::high_water(&tx)?;
        let resolved = resolve_inputs(&tx, &id, &launch, cutoff)?;
        if local_repository(&resolved)? != plan.repository.as_ref() {
            return Err(Error::Conflict(
                "repository context changed during admission",
            ));
        }
        if launch.repository_context.is_some()
            || launch.repository.is_some() != (resolved.project_id == agent_work::PROJECT)
        {
            return Err(Error::InvalidActivity);
        }
        if matches!(repository, Err(Error::Conflict(REPOSITORY_LOOKUP_FAILED)))
            && resolved.project_id != agent_work::PROJECT
            && let Some(entry) = &plan.repository
        {
            // The winner and fresh reservation were rechecked above. Do not
            // hold a replacement declaration or retain this diagnostic on disk.
            self.repository_lookup_failure = Some((plan.run, entry.source.clone()));
        }
        match (plan.repository, repository?) {
            (Some(entry), Some(repository)) if matches_repository(&entry, &repository) => {
                launch.repository = Some(repository);
                launch.repository_context = Some(RepositoryContext {
                    source: entry.source,
                    checkout_dir: entry.repository.checkout_dir,
                });
            }
            (None, None) => {}
            _ => return Err(Error::InvalidActivity),
        }
        let admitted_at: i64 = tx.query_row("SELECT unixepoch()", [], |row| row.get(0))?;
        launch.admitted_at = Some(admitted_at);
        tx.execute(
            "UPDATE runs SET execution_id=?,owner_deadline=?,stop_pending=1,agent_activity_cutoff=?,launch=? WHERE id=?",
            params![plan.execution.to_string(), now + recovery::GRACE, cutoff, serde_json::to_string(&launch)?, id],
        )?;
        tx.execute(
            "INSERT INTO activity(kind,actor,run_id,timestamp) VALUES('agent_started',?1,?1,?2)",
            params![id, admitted_at],
        )?;
        tx.commit()?;
        Ok(cutoff)
    }

    #[cfg(test)]
    pub(super) fn admit_agent(
        &mut self,
        run: Uuid,
        key: &str,
        execution: Uuid,
        check: impl FnOnce(&Transaction<'_>) -> Result<()>,
    ) -> Result<i64> {
        match self.plan_agent_admission(run, key, execution, |_, _| Ok(()))? {
            Admission::Replay(cutoff) => Ok(cutoff),
            Admission::Pending(plan) => {
                let repository = plan.resolve_repository();
                self.finish_agent_admission(*plan, key, repository, check)
            }
        }
    }

    pub(super) fn claim_issue(
        &mut self,
        run: Uuid,
        key: &str,
        execution: Uuid,
        request: ClaimRequest,
        pickup: impl FnOnce(&Transaction<'_>, ClaimPickup<'_>) -> Result<Option<Uuid>>,
    ) -> Result<Uuid> {
        self.agent_transaction(run, key, execution, |tx, run| {
            let issue = request.issue.to_string();
            let previous = tx.query_row(
                "SELECT id, issue_id=?3 AND observed_version=?4
                 FROM claims WHERE run_id=?1 AND request_id=?2",
                params![run, request.request.to_string(), issue, request.version],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
            ).optional()?;
            if let Some((id, exact)) = previous {
                return if exact { parse_id(&id) } else { Err(Error::Conflict("claim request changed")) };
            }
            restore::allow_work(tx)?;
            let observed = tx.query_row(
                "SELECT r.agent_project,i.workflow_id,h.revision,i.workflow_state,p.revision,i.state_entry_version
                 FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id
                 JOIN runs r ON r.id=?1 CROSS JOIN routing_policy p
                 WHERE i.id=?2 AND i.version=?3
                 AND (i.project_id,i.workflow_id,i.workflow_state)=(r.agent_project,r.agent_workflow,r.agent_state)
                 AND p.singleton=1
                 AND NOT EXISTS(SELECT 1 FROM claims WHERE issue_id=i.id AND outcome IS NULL)",
                params![run, issue, request.version],
                |row| Ok((row.get::<_, String>(0)?,row.get::<_, String>(1)?,row.get(2)?,row.get::<_, String>(3)?,row.get(4)?,row.get::<_, i64>(5)?)),
            ).optional()?;
            let Some((project, workflow, workflow_revision, state, policy_revision, entry)) = observed else {
                return Err(Error::Conflict("issue cannot be claimed at the observed version"));
            };
            // Authorize against the current route and keep the server's decision
            // as an audit observation, independently of caller replay intent.
            let route = pickup(tx, ClaimPickup { request, project: &project, workflow: &workflow, workflow_revision, state: &state, policy_revision })?;
            let id = Uuid::new_v4();
            tx.execute(
                "INSERT INTO claims(id,run_id,issue_id,state_entry,observed_version,request_id,route_observation) VALUES(?,?,?,?,?,?,?)",
                params![id.to_string(), run, issue, entry, request.version, request.request.to_string(), route.map(|id| id.to_string())],
            )?;
            claim_event(tx, "issue_claimed", &id.to_string())?;
            if super::agent_routes::withdraw(tx, request.issue)?.is_some() {
                event(tx, "route_exited", "server", &issue, Some(run))?;
            }
            Ok(id)
        })
    }

    pub(crate) fn claim_action(
        &mut self,
        run: Uuid,
        key: &str,
        execution: Uuid,
        claim: Uuid,
        action: &str,
        body: TakeClaimAction,
    ) -> Result<ActionReceipt> {
        self.agent_transaction(run, key, execution, |tx, run| {
            take_claim_action(tx, run, &claim.to_string(), action, body)
        })
    }

    pub(crate) fn issue_claim_action(
        &mut self,
        run: Uuid,
        key: &str,
        execution: Uuid,
        issue: Uuid,
        action: &str,
        body: TakeClaimAction,
    ) -> Result<ActionReceipt> {
        self.agent_transaction(run, key, execution, |tx, run| {
            let issue = issue.to_string();
            issues::require_agent_issue(tx, run, &issue)?;
            let claim = match transition_claim_at_version(tx, run, &issue, body.base_version)? {
                Some(claim) => claim,
                None => live_claim_for_issue(tx, run, &issue)?,
            };
            take_claim_action(tx, run, &claim, action, body)
        })
    }

    pub(crate) fn claim_workflow(
        &mut self,
        run: Uuid,
        key: &str,
        execution: Uuid,
        claim: Uuid,
    ) -> Result<ClaimWorkflow> {
        self.agent_transaction(run, key, execution, |tx, run| {
            let (issue, _) = current_claim(tx, run, &claim.to_string())?;
            let (project, _) = agent_scope(tx, run)?;
            issues::require_project_issue(tx, &project, &issue)?;
            inspect_claim_issue(tx, &project, &issue)
        })
    }

    pub(crate) fn issue_claim_workflow(
        &mut self,
        run: Uuid,
        key: &str,
        execution: Uuid,
        issue: Uuid,
    ) -> Result<ClaimWorkflow> {
        self.agent_transaction(run, key, execution, |tx, run| {
            let issue = issue.to_string();
            let (project, _) = agent_scope(tx, run)?;
            issues::require_project_issue(tx, &project, &issue)?;
            live_claim_for_issue(tx, run, &issue)?;
            inspect_claim_issue(tx, &project, &issue)
        })
    }

    pub(super) fn agent_transaction<T>(
        &mut self,
        run: Uuid,
        key: &str,
        execution: Uuid,
        op: impl FnOnce(&Transaction<'_>, &str) -> Result<T>,
    ) -> Result<T> {
        if !self.keys.valid_run(run, key) {
            return Err(Error::Unauthorized);
        }
        self.sweep_at((self.clock)())?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let run = run.to_string();
        let live: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE id=? AND issue_id IS NULL AND execution_id=?
                AND seed_id=? AND recovery IS NULL AND finish IS NULL)",
            params![run, execution.to_string(), self.keys.fingerprint()],
            |row| row.get(0),
        )?;
        if !live {
            return Err(Error::Unauthorized);
        }
        let result = op(&tx, &run)?;
        tx.commit()?;
        Ok(result)
    }
}

// The visit history index seeks the event at the resulting issue version.
// Match the original claim before checking the full action intent.
fn transition_claim_at_version(
    tx: &Transaction<'_>,
    run: &str,
    issue: &str,
    base_version: i64,
) -> Result<Option<String>> {
    let version = base_version
        .checked_add(1)
        .ok_or(Error::Conflict("issue version exhausted"))?;
    let mut statement = tx.prepare(
        "SELECT c.id FROM activity a INDEXED BY artifact_visit_history
         JOIN claims c ON c.id=a.claim_id AND c.run_id=a.run_id AND c.issue_id=a.issue_id
         WHERE a.issue_id=?1 AND a.issue_version=?2 AND a.run_id=?3 AND a.actor=?3
           AND a.kind IN ('issue_created','proposal_approved','issue_transitioned','issue_directly_moved')
           AND a.kind='issue_transitioned' AND c.outcome='transitioned'
         LIMIT 2",
    )?;
    let mut rows = statement.query(params![issue, version, run])?;
    let first = rows.next()?.map(|row| row.get(0)).transpose()?;
    if rows.next()?.is_some() {
        return Err(Error::Conflict("ambiguous claim action receipt"));
    }
    Ok(first)
}

pub(super) fn live_claim_for_issue(tx: &Transaction<'_>, run: &str, issue: &str) -> Result<String> {
    tx.query_row(
        "SELECT c.id FROM claims c JOIN issues i ON i.id=c.issue_id
         WHERE c.issue_id=? AND c.run_id=? AND c.outcome IS NULL
           AND c.state_entry=i.state_entry_version",
        params![issue, run],
        |row| row.get(0),
    )
    .optional()?
    .ok_or(Error::Unauthorized)
}

fn take_claim_action(
    tx: &Transaction<'_>,
    run: &str,
    claim: &str,
    action: &str,
    body: TakeClaimAction,
) -> Result<ActionReceipt> {
    if body.evidence_versions.len() > shunt::workflow_graph::MAX_REQUIREMENTS {
        return Err(Error::Invalid("too many observed artifact versions"));
    }
    let intent = serde_json::to_string(&(action, &body))?;
    let (issue, outcome, prior, receipt, current, revision): (String, Option<String>, Option<String>, Option<String>, bool, u32) = tx.query_row(
        "SELECT c.issue_id,c.outcome,c.action_intent,c.action_receipt,c.state_entry IS i.state_entry_version,h.revision
         FROM claims c JOIN issues i ON i.id=c.issue_id
         JOIN workflow_heads h ON h.id=i.workflow_id WHERE c.id=? AND c.run_id=?",
        params![claim, run], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?)),
    ).optional()?.ok_or(Error::Unauthorized)?;
    if let (Some(prior), Some(receipt)) = (prior, receipt) {
        return if prior == intent {
            Ok(serde_json::from_str(&receipt)?)
        } else {
            Err(Error::Conflict("claim action changed"))
        };
    }
    restore::allow_work(tx)?;
    if !current || outcome.is_some() {
        return Err(Error::Conflict("claim is no longer current"));
    }
    if revision != body.workflow_revision {
        return Err(Error::Conflict(
            "stale workflow_revision. GET the claim workflow again",
        ));
    }
    let view = transitions::change_state(
        tx,
        &issue,
        transitions::ActionAuthor::Agent(run),
        Some(claim),
        action,
        TakeAction {
            base_version: body.base_version,
            evidence_versions: body.evidence_versions,
        },
    )?;
    let entry = view.entry.into_option().ok_or(Error::InvalidActivity)?;
    let receipt = ActionReceipt {
        state: entry.state.as_str().into(),
        version: view.version,
    };
    tx.execute("UPDATE issues SET strikes=0 WHERE id=?", [issue])?;
    tx.execute(
        "UPDATE claims SET outcome='transitioned',action_intent=?,action_receipt=? WHERE id=?",
        params![intent, serde_json::to_string(&receipt)?, claim],
    )?;
    Ok(receipt)
}

fn inspect_claim_issue(tx: &Transaction<'_>, project: &str, issue: &str) -> Result<ClaimWorkflow> {
    let task = tx.query_row("SELECT task FROM issues WHERE id=?", [issue], |row| {
        row.get(0)
    })?;
    let mut view = transitions::workflow(tx, issue, shunt::workflow::Actor::Run)?;
    gates::preflight(tx, issue, &mut view)?;
    let blockers = proposals::effective_blockers(tx, issue)?;
    let has_effective_blocker = !blockers.is_empty();
    view.effective_blockers = proposals::visible_blockers(tx, project, blockers)?;
    Ok(ClaimWorkflow {
        view,
        task,
        has_effective_blocker,
    })
}

/// Resolve the issue and version authorized by a live claim in the write transaction.
pub(super) fn current_claim(tx: &Transaction<'_>, run: &str, claim: &str) -> Result<(String, i64)> {
    tx.query_row(
        "SELECT i.id,i.version FROM claims c JOIN issues i ON i.id=c.issue_id
         WHERE c.id=? AND c.run_id=? AND c.outcome IS NULL AND c.state_entry=i.state_entry_version",
        params![claim, run],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()?
    .ok_or(Error::Unauthorized)
}

// Both archive and sibling history use the same typed lifecycle evidence.
pub(crate) const LIFECYCLE_EVIDENCE: &str = "
    SELECT a.run_id,
           count(*) FILTER (WHERE a.kind='agent_registered') AS registrations,
           min(a.sequence) FILTER (WHERE a.kind='agent_registered'
               AND a.actor=r.runner AND a.issue_id IS NULL AND a.claim_id IS NULL) AS registered,
           count(*) FILTER (WHERE a.kind='agent_started') AS starts,
           min(a.sequence) FILTER (WHERE a.kind='agent_started'
               AND a.actor=r.id AND a.issue_id IS NULL AND a.claim_id IS NULL
               AND a.sequence>r.agent_activity_cutoff) AS started,
           count(*) FILTER (WHERE a.kind='local_stop_verified') AS stops,
           min(a.sequence) FILTER (WHERE a.kind='local_stop_verified' AND a.actor=r.runner
               AND a.issue_id IS NULL AND a.claim_id IS NULL
               AND a.sequence>r.settlement_sequence) AS stopped
    FROM activity a JOIN lifecycle_runs r ON r.id=a.run_id
    WHERE a.kind IN ('agent_registered','agent_started','local_stop_verified')
    GROUP BY a.run_id";

pub(crate) const INVALID_LIFECYCLE: &str = "
    e.registrations IS NOT 1 OR e.registered IS NULL
    OR e.registered>=r.settlement_sequence
    OR CASE WHEN r.execution_id IS NULL THEN coalesce(e.starts,0)<>0
        ELSE e.starts<>1 OR e.started IS NULL OR e.registered>r.agent_activity_cutoff
          OR e.registered>=e.started OR r.settlement_sequence<=e.started END
    OR ((r.finished OR r.recovery IS NOT NULL) <> (r.settlement_sequence IS NOT NULL))
    OR (r.settlement_sequence IS NOT NULL AND (
        terminal.run_id IS NOT r.id OR terminal.issue_id IS NOT NULL OR terminal.claim_id IS NOT NULL
        OR terminal.timestamp IS NOT r.settlement_timestamp
        OR terminal.kind IS NOT CASE WHEN r.recovery='cancelled'
            THEN 'agent_cancelled' ELSE 'run_finished' END
        OR terminal.actor IS NOT CASE WHEN r.finished THEN r.id
            WHEN r.recovery='cancelled' THEN 'user' ELSE 'server' END
    ))
    OR (CASE WHEN r.execution_id IS NOT NULL AND NOT r.stop_pending
        THEN e.stops=1 AND e.stopped IS NOT NULL ELSE coalesce(e.stops,0)=0 END) IS NOT TRUE";

pub(super) fn run_event(tx: &Transaction<'_>, kind: &str, actor: &str, run: &str) -> Result<()> {
    tx.execute(
        "INSERT INTO activity(kind,actor,run_id) VALUES(?,?,?)",
        params![kind, actor, run],
    )?;
    Ok(())
}

pub(super) fn claim_event(tx: &Transaction<'_>, kind: &str, claim: &str) -> Result<()> {
    claim_event_as(tx, kind, claim, None)
}

pub(super) fn claim_event_as(
    tx: &Transaction<'_>,
    kind: &str,
    claim: &str,
    actor: Option<&str>,
) -> Result<()> {
    tx.execute(
        "INSERT INTO activity(kind, actor, issue_id, run_id, claim_id, workflow_state, issue_version)
         SELECT ?1,coalesce(?3,c.run_id),c.issue_id,c.run_id,c.id,i.workflow_state,i.version FROM claims c
         JOIN issues i ON i.id=c.issue_id WHERE c.id=?2", params![kind,claim,actor],
    )?;
    Ok(())
}

fn settle_claims(tx: &Transaction<'_>, run: &str, end: ClaimEnd) -> Result<bool> {
    let claims = tx
        .prepare(
            "SELECT c.id,i.id,i.strikes,c.state_entry IS i.state_entry_version
             FROM claims c JOIN issues i ON i.id=c.issue_id
             WHERE c.run_id=? AND c.outcome IS NULL",
        )?
        .query_map([run], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, u32>(2)?,
                row.get::<_, bool>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut any_stalled = false;
    for (claim, issue, strikes, current) in claims {
        let end = if !current && end != ClaimEnd::OfflineGraceExpired {
            ClaimEnd::Revoked
        } else {
            end
        };
        let settlement = Claim::live()
            .settle(end, strikes, STALL_LIMIT)
            .ok_or(Error::InvalidActivity)?;
        if let StrikeChange::Add { consecutive, .. } = settlement.strikes {
            tx.execute(
                "UPDATE issues SET strikes=?,version=version+1 WHERE id=?",
                params![consecutive, issue],
            )?;
            any_stalled = true;
        }
        let (outcome, event) = match settlement.outcome {
            ClaimOutcome::Stalled => ("stalled", "claim_stalled"),
            ClaimOutcome::Revoked => ("revoked", "claim_revoked"),
            ClaimOutcome::Expired => ("expired", "claim_expired"),
            _ => return Err(Error::InvalidActivity),
        };
        tx.execute(
            "UPDATE claims SET outcome=? WHERE id=?",
            params![outcome, claim],
        )?;
        claim_event(tx, event, &claim)?;
    }
    Ok(any_stalled)
}

fn terminate(tx: &Transaction<'_>, run: &str, started: bool, end: ClaimEnd) -> Result<()> {
    settle_claims(tx, run, end)?;
    tx.execute(
        "UPDATE runs SET recovery=? WHERE id=?",
        params![
            if started {
                "interrupted"
            } else {
                "launch_timeout"
            },
            run
        ],
    )?;
    record_terminal(tx, "server", run)
}

pub(crate) fn expire(tx: &Transaction<'_>, now: i64) -> Result<bool> {
    let due = tx.prepare(
        "SELECT id, execution_id IS NOT NULL FROM runs WHERE issue_id IS NULL AND finish IS NULL AND recovery IS NULL
         AND COALESCE(reconcile_deadline,owner_deadline,assignment_deadline)<=?",
    )?.query_map([now], |row| Ok((row.get::<_, String>(0)?,row.get::<_, bool>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (run, started) in &due {
        terminate(tx, run, *started, ClaimEnd::OfflineGraceExpired)?;
    }
    Ok(!due.is_empty())
}

pub(super) fn observe(
    tx: &Transaction<'_>,
    run: Uuid,
    report: &OwnershipReport,
    now: i64,
) -> Result<Option<(Directive, bool)>> {
    if !is_agent(tx, run)? {
        return Ok(None);
    }
    let run = run.to_string();
    let expired = recovery::expire(tx, now)?;
    let Some((execution, active, stop, recovered)): Option<(Option<String>, bool, bool, bool)> = tx
        .query_row(
            "SELECT execution_id, finish IS NULL AND recovery IS NULL,stop_pending,recovery IS NOT NULL
         FROM runs WHERE id=? AND runner=? AND issue_id IS NULL",
            params![run, RUNNER_ID],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let Some(execution) = execution else {
        let directive = if !active || restore::identity(tx)?.is_some() {
            Directive::Stop
        } else if matches!(report.observation, Ownership::Live) {
            Directive::Continue
        } else {
            Directive::AwaitAdmission
        };
        return Ok(Some((directive, expired)));
    };
    if !stop || execution != report.execution_id.to_string() {
        return Ok(Some((Directive::Stop, expired)));
    }
    if matches!(report.observation, Ownership::Live) {
        if recovered || restore::identity(tx)?.is_some() {
            return Ok(Some((Directive::Stop, expired)));
        }
        // A finished executor may be replaying the terminal report after a lost response.
        if active {
            tx.execute(
                "UPDATE runs SET owner_deadline=?,reconcile_deadline=NULL WHERE id=?",
                params![now + recovery::GRACE, run],
            )?;
        }
        return Ok(Some((Directive::Continue, expired)));
    }
    if active {
        terminate(tx, &run, true, ClaimEnd::AgentCrashed)?;
    }
    let stopped = matches!(report.observation, Ownership::Stopped);
    if stopped {
        tx.execute("UPDATE runs SET stop_pending=0 WHERE id=?", [&run])?;
        run_event(tx, "local_stop_verified", RUNNER_ID, &run)?;
    }
    Ok(Some((Directive::Stop, expired || active || stopped)))
}

pub(super) fn revoke_issue(tx: &Transaction<'_>, issue: &str) -> Result<()> {
    if let Some(claim) = tx
        .query_row(
            "UPDATE claims SET outcome='revoked' WHERE issue_id=? AND outcome IS NULL RETURNING id",
            [issue],
            |row| row.get::<_, String>(0),
        )
        .optional()?
    {
        claim_event(tx, "claim_revoked", &claim)?;
    }
    Ok(())
}

pub(super) fn is_agent(db: &Connection, run: Uuid) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runs WHERE id=? AND runner=? AND issue_id IS NULL)",
        params![run.to_string(), RUNNER_ID],
        |row| row.get(0),
    )?)
}

fn record_terminal(tx: &Transaction<'_>, actor: &str, run: &str) -> Result<()> {
    run_event(tx, "run_finished", actor, run)?;
    record_settlement(tx, run, tx.last_insert_rowid())
}

impl Store {
    /// Resolve launch-scoped inputs with the stored instance cutoff and live
    /// execution authority in the same transaction.
    pub(crate) fn with_agent_launch<T>(
        &mut self,
        run: Uuid,
        key: &str,
        execution: Uuid,
        resolve: impl FnOnce(&Transaction<'_>, AgentLaunch, i64) -> Result<T>,
    ) -> Result<T> {
        self.agent_transaction(run, key, execution, |tx, run| {
            restore::allow_work(tx)?;
            let (launch, cutoff): (String, i64) = tx.query_row(
                "SELECT launch,agent_activity_cutoff FROM runs WHERE id=?",
                [run],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            resolve(tx, serde_json::from_str(&launch)?, cutoff)
        })
    }

    pub(crate) fn agent_inputs(
        &mut self,
        run: Uuid,
        key: &str,
        execution: Uuid,
    ) -> Result<AgentInputs> {
        self.with_agent_launch(run, key, execution, |tx, mut launch, cutoff| {
            let context = resolve_inputs(tx, &run.to_string(), &launch, cutoff)?;
            launch.guidance.clone_from(&context.instructions);
            let repository = launch.repository.take().ok_or(Error::InvalidActivity)?;
            Ok(AgentInputs {
                launch: launch.with_repository(repository),
                activity_cutoff: cutoff,
                context,
            })
        })
    }

    pub(crate) fn agent_log(
        &mut self,
        run: Uuid,
        key: &str,
        execution: Uuid,
        chunk: LogChunk,
    ) -> Result<()> {
        self.agent_transaction(run, key, execution, |tx, id| {
            if chunk.sequence == 0 || chunk.sequence > 128 || chunk.text.len() > LOG_LIMIT {
                return Err(Error::Invalid("invalid log bounds"));
            }
            let encoded = serde_json::to_string(&chunk)?;
            let old: Option<String> = tx
                .query_row(
                    "SELECT chunk FROM run_logs WHERE run_id=? AND sequence=?",
                    params![id, chunk.sequence],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(old) = old {
                return if old == encoded {
                    Ok(())
                } else {
                    Err(Error::Conflict("log replay changed"))
                };
            }
            let next: u32 = tx.query_row(
                "SELECT coalesce(max(sequence),0)+1 FROM run_logs WHERE run_id=?",
                [id],
                |row| row.get(0),
            )?;
            if chunk.sequence != next {
                return Err(Error::Conflict("missing prior log chunk"));
            }
            tx.execute(
                "INSERT INTO run_logs VALUES(?,?,?)",
                params![id, chunk.sequence, encoded],
            )?;
            run_event(tx, "log_appended", id, id)
        })
    }

    pub(super) fn finish_agent(
        &mut self,
        run: Uuid,
        key: &str,
        execution: Uuid,
        report: Finish,
    ) -> Result<Settlement> {
        if !self.keys.valid_run(run, key) {
            return Err(Error::Unauthorized);
        }
        self.sweep_at((self.clock)())?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = run.to_string();
        let (launch, prior, receipt): (String, Option<String>, Option<String>) = tx
            .query_row(
                "SELECT launch,finish,receipt FROM runs WHERE id=? AND issue_id IS NULL AND
             execution_id=? AND seed_id=? AND recovery IS NULL",
                params![id, execution.to_string(), self.keys.fingerprint()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?
            .ok_or(Error::Unauthorized)?;
        let encoded = serde_json::to_string(&report)?;
        if let (Some(prior), Some(receipt)) = (prior, receipt) {
            if prior != encoded {
                return Err(Error::Unauthorized);
            }
            return Ok(Settlement {
                receipt: serde_json::from_str(&receipt)?,
                recorded: false,
            });
        }
        if let Some(usage) = &report.usage
            && serde_json::to_vec(usage)?.len() > USAGE_LIMIT
        {
            return Err(Error::Invalid("usage report exceeds the limit"));
        }
        let launch: AgentLaunch = serde_json::from_str(&launch)?;
        launch.check_reported_checkout(&report.process)?;
        let end = match report.process {
            ProcessResult::Interrupted { .. } => ClaimEnd::AgentCrashed,
            _ => ClaimEnd::AgentExited,
        };
        let stalled = settle_claims(&tx, &id, end)?;
        let progressed: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM claims WHERE run_id=? AND outcome IN ('transitioned','handed_off'))",
            [&id],
            |row| row.get(0),
        )?;
        let outcome = if stalled {
            "stalled"
        } else if progressed {
            "progress"
        } else if matches!(report.process, ProcessResult::LaunchFailed { .. }) {
            "launch_failed"
        } else {
            "completed"
        };
        let receipt = Receipt {
            run_id: run,
            process: report.process,
            outcome: outcome.into(),
            usage: report
                .usage
                .map(|raw| Usage::from_model_effort(raw, &launch.model, &launch.effort)),
        };
        tx.execute(
            "UPDATE runs SET finish=?,receipt=? WHERE id=?",
            params![encoded, serde_json::to_string(&receipt)?, id],
        )?;
        record_terminal(&tx, &id, &id)?;
        tx.commit()?;
        Ok(Settlement {
            receipt,
            recorded: true,
        })
    }

    pub(crate) fn agent_history(&self, user: &str, run: Uuid) -> Result<AgentHistory> {
        if !self.keys.user(user) {
            return Err(Error::Unauthorized);
        }
        let id = run.to_string();
        let run_record = self.db.query_row(
            "SELECT agent_workflow,agent_state,agent_activity_cutoff,receipt,recovery,stop_pending,
                    settlement_sequence,execution_id IS NOT NULL,runner,
                    json_extract(launch,'$.model'),json_extract(launch,'$.effort'),
                    json_extract(launch,'$.workflow_revision'),launch,agent_project
             FROM runs WHERE id=? AND issue_id IS NULL",
            [&id],
            |row| Ok((
                row.get::<_,String>(0)?, row.get::<_,String>(1)?, row.get::<_,Option<i64>>(2)?,
                row.get::<_,Option<String>>(3)?, row.get::<_,Option<String>>(4)?, row.get::<_,bool>(5)?,
                row.get::<_,Option<i64>>(6)?, row.get::<_,bool>(7)?, row.get::<_,String>(8)?,
                row.get::<_,String>(9)?, row.get::<_,String>(10)?, row.get::<_,u32>(11)?, row.get::<_,String>(12)?, row.get::<_,String>(13)?,
            )),
        ).optional()?.ok_or(Error::Missing)?;
        let (
            workflow,
            state,
            cutoff,
            receipt,
            recovery,
            stop,
            sequence,
            admitted,
            runner,
            model,
            effort,
            workflow_revision,
            launch,
            project_id,
        ) = run_record;
        let launch: AgentLaunch = serde_json::from_str(&launch)?;
        let launch_context = cutoff
            .map(|cutoff| resolve_inputs(&self.db, &id, &launch, cutoff))
            .transpose()?;
        let mut query = self.db.prepare(
            "SELECT c.id,c.issue_id,c.state_entry,c.outcome,h.base_version,h.blockers
             FROM claims c LEFT JOIN claim_handoffs h ON h.claim_id=c.id
             WHERE c.run_id=? ORDER BY c.issue_id,c.state_entry,c.id",
        )?;
        let mut rows = query.query([&id])?;
        let mut claims = Vec::new();
        while let Some(row) = rows.next()? {
            let handoff = row
                .get::<_, Option<i64>>(4)?
                .map(|base_version| -> Result<_> {
                    proposals::decode_handoff(base_version, &row.get::<_, String>(5)?)
                })
                .transpose()?;
            claims.push(HistoryClaim {
                id: row.get(0)?,
                issue_id: row.get(1)?,
                state_entry: row.get(2)?,
                outcome: row.get(3)?,
                handoff,
            });
        }
        let logs = self
            .db
            .prepare("SELECT chunk FROM run_logs WHERE run_id=? ORDER BY sequence")?
            .query_map([&id], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .iter()
            .map(|chunk| serde_json::from_str::<LogChunk>(chunk))
            .collect::<serde_json::Result<Vec<_>>>()?;
        let receipt = receipt
            .as_deref()
            .map(serde_json::from_str::<Receipt>)
            .transpose()?;
        Ok(AgentHistory {
            run_id: run,
            project_id,
            workflow,
            workflow_revision,
            state,
            activity_cutoff: cutoff,
            phase: run_phase(receipt.is_some() || recovery.is_some(), admitted),
            launch_context,
            admitted_at: launch.admitted_at,
            repository: launch.repository,
            repository_context: launch.repository_context,
            runner,
            model,
            effort,
            usage_scope: "agent_run",
            claims,
            logs,
            settlement: receipt,
            recovery,
            stop_pending: stop,
            settlement_sequence: sequence,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::recovery_tests::{Fixture, local_git_fixture, repository_fixture_item};
    use shunt::context::{ContextPayload, ContextScope};

    #[test]
    fn sibling_admission_freezes_only_its_project_repository() -> anyhow::Result<()> {
        const SIBLING: &str = "sibling";
        let fixture = Fixture::new();
        let mut store = fixture.open();
        let configured_fixture = Fixture::new();
        let configured = local_git_fixture(&configured_fixture);
        store.repository = Ok(Repository::local(configured.clone(), "main".into())?);
        let declared = local_git_fixture(&fixture);
        let workflow = definitions::STARTER_WORKFLOW.to_string();
        store.db.execute(
            "INSERT INTO projects(id,name,default_workflow_id) VALUES(?1,?1,?2)",
            params![SIBLING, workflow],
        )?;
        let start_request = Uuid::new_v4();
        let register = |store: &mut Store| {
            store.register_agent(
                "test-runner",
                start_request,
                (SIBLING, &workflow, WorkflowStateId::IMPLEMENT.as_str()),
                "local",
                |_| Ok(()),
            )
        };
        let run = register(&mut store)?;
        assert_eq!(register(&mut store)?, run);
        let key = store.keys.issue(run);
        let execution = Uuid::new_v4();
        let stored = |store: &Store| -> anyhow::Result<String> {
            Ok(store.db.query_row(
                "SELECT launch FROM runs WHERE id=?",
                [run.to_string()],
                |row| row.get(0),
            )?)
        };
        let pending = stored(&store)?;
        let launch: AgentLaunch = serde_json::from_str(&pending)?;
        assert!(launch.repository.is_none());
        assert!(launch.repository_context.is_none());
        verify_repository_context(&store.db, &run.to_string(), &launch, None, None)?;
        assert!(!pending.contains(configured.to_str().unwrap()));
        verify_startup_project_scope(&store.db)?;
        assert!(matches!(
            store.agent_inputs(run, &key, execution),
            Err(Error::Unauthorized)
        ));

        let plan =
            |store: &mut Store| store.plan_agent_admission(run, &key, execution, |_, _| Ok(()));
        let expect_pending = |store: &mut Store| -> anyhow::Result<AdmissionPlan> {
            match plan(store)? {
                Admission::Pending(plan) => Ok(*plan),
                Admission::Replay(_) => anyhow::bail!("expected a fresh admission plan"),
            }
        };
        let assert_pending = |store: &Store| -> anyhow::Result<()> {
            assert_eq!(stored(store)?, pending);
            let starts: i64 = store.db.query_row(
                "SELECT count(*) FROM activity WHERE kind='agent_started' AND run_id=?",
                [run.to_string()],
                |row| row.get(0),
            )?;
            assert_eq!(starts, 0);
            Ok(())
        };
        assert!(matches!(plan(&mut store), Err(Error::Conflict(_))));
        let mut global = repository_fixture_item(SIBLING, &configured, Some("main"));
        global.scope = ContextScope::Global;
        store.owner_context_put("test-user", None, global)?;
        assert!(matches!(plan(&mut store), Err(Error::Conflict(_))));

        let mut edit = repository_fixture_item(SIBLING, &declared, None);
        store.owner_context_put("test-user", Some(SIBLING), edit.clone())?;
        assert!(matches!(plan(&mut store), Err(Error::Conflict(_))));
        assert_pending(&store)?;

        let update =
            |store: &mut Store, edit: &mut context::UpsertContextItem, revision, branch: &str| {
                edit.base_revision = revision;
                let ContextPayload::Repository(repository) = &mut edit.payload else {
                    unreachable!()
                };
                repository.reference = Some(branch.into());
                store.owner_context_put("test-user", Some(SIBLING), edit.clone())
            };
        update(&mut store, &mut edit, 1, "missing-fixture-branch")?;
        let missing = expect_pending(&mut store)?;
        let unresolved = missing.resolve_repository();
        assert!(matches!(unresolved, Err(Error::Conflict(_))));
        assert!(matches!(
            store.finish_agent_admission(missing, &key, unresolved, |_| Ok(())),
            Err(Error::Conflict(_))
        ));
        assert_pending(&store)?;

        update(&mut store, &mut edit, 2, "main")?;
        let stale = expect_pending(&mut store)?;
        let previous_lookup = stale.resolve_repository();
        let winner = update(&mut store, &mut edit, 3, "HEAD")?;
        assert!(matches!(
            store.finish_agent_admission(stale, &key, previous_lookup, |_| Ok(())),
            Err(Error::Conflict(
                "repository context changed during admission"
            ))
        ));
        assert_pending(&store)?;

        let mismatched = expect_pending(&mut store)?;
        let configured_checkout = Repository::local(configured.clone(), "HEAD".into())?;
        assert!(matches!(
            store.finish_agent_admission(mismatched, &key, Ok(Some(configured_checkout)), |_| {
                Ok(())
            }),
            Err(Error::InvalidActivity)
        ));
        assert_pending(&store)?;

        let current = expect_pending(&mut store)?;
        let repository = current.resolve_repository();
        let cutoff = store.finish_agent_admission(current, &key, repository, |_| Ok(()))?;
        let inputs = store.agent_inputs(run, &key, execution)?;
        let commit = Repository::local(declared.clone(), "main".into())?.commit;
        assert_eq!(inputs.activity_cutoff, cutoff);
        assert_eq!(inputs.context.project_id, SIBLING);
        assert_eq!(inputs.launch.repository.path, declared);
        assert_eq!(inputs.launch.repository.commit, commit);
        assert_eq!(inputs.launch.repository.revision, "HEAD");
        let provenance = inputs.launch.repository_context.as_ref().unwrap();
        assert_eq!(provenance.source.item_id, winner.item_id);
        assert_eq!(provenance.source.revision, winner.revision);
        assert_eq!(
            provenance.source.activity_sequence,
            winner.activity_sequence
        );
        assert_eq!(provenance.source.scope, winner.scope);
        assert_eq!(provenance.checkout_dir, "workspace");
        assert!(matches!(plan(&mut store)?, Admission::Replay(replay) if replay == cutoff));
        assert!(matches!(
            store.plan_agent_admission(run, &key, Uuid::new_v4(), |_, _| Ok(())),
            Err(Error::Unauthorized)
        ));
        let frozen = serde_json::from_str(&stored(&store)?)?;
        verify_repository_context(
            &store.db,
            &run.to_string(),
            &frozen,
            Some(cutoff),
            Some(cutoff),
        )?;
        verify_startup_project_scope(&store.db)?;
        Ok(())
    }
}
