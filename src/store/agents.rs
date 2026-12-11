//! Transactions shared by the agent launch and claim entry points.
use super::*;
use rusqlite::TransactionBehavior;
use shunt::claim_lifecycle::{Claim, ClaimEnd, ClaimOutcome, StrikeChange};
use shunt::context::briefing::{CURRENT_REVISION, RunBriefing};
use shunt::context::{
    ContextSource, LaunchBounds, LaunchContextOutcome, ResolvedLaunchContext, ResolvedRepository,
};

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AgentLaunch {
    pub repositories: Vec<FrozenRepository>,
    pub harness: String,
    pub runner_name: String,
    pub model: String,
    pub effort: String,
    pub workflow_revision: u32,
    pub admitted_at: Option<i64>,
    // Missing on pending runs and on stored admissions from before the briefing existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub briefing_revision: Option<u32>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize, ts_rs::TS)]
#[serde(deny_unknown_fields)]
pub(crate) struct FrozenRepository {
    pub name: String,
    pub source: ContextSource,
    pub checkout_dir: String,
    pub repository: Repository,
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
    repositories: Vec<FrozenRepository>,
    runner: String,
    runner_name: String,
    profile: String,
    harness: String,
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

/// Assignment metadata is frozen by revision, including on lost-response replay.
pub(super) fn assignment_names(
    db: &Connection,
    project: &str,
    state: &str,
    definition: u32,
) -> Result<(String, String, String)> {
    let instance: String = if crate::deployment::attached(db)? {
        db.query_row(
            "SELECT instance_id FROM deployment_instance_binding WHERE singleton=1",
            [],
            |row| row.get(0),
        )?
    } else {
        "local".into()
    };
    let (_, workflow_name, state_name) = archived_names(db, state, definition)?;
    Ok((format!("{instance}/{project}"), workflow_name, state_name))
}

fn archived_names(
    db: &Connection,
    state: &str,
    definition: u32,
) -> Result<(String, String, String)> {
    Ok(db.query_row(
        "SELECT d.workflow_id,d.name,s.name FROM workflow_definitions d
         JOIN workflow_states s ON s.revision=d.revision WHERE d.revision=?1 AND s.id=?2",
        params![definition, state],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?)
}

impl AgentLaunch {
    pub(crate) fn check_reported_checkout(&self, process: &ProcessResult) -> Result<()> {
        let (checkouts, completed_checkout) = match process {
            ProcessResult::Exited { checkouts, .. } | ProcessResult::Interrupted { checkouts } => {
                (checkouts, true)
            }
            ProcessResult::LaunchFailed { checkouts, .. } => (checkouts, false),
        };
        if (completed_checkout || !checkouts.is_empty())
            && !self
                .repositories
                .iter()
                .map(|entry| (&entry.checkout_dir, &entry.repository.commit))
                .eq(checkouts
                    .iter()
                    .map(|entry| (&entry.checkout_dir, &entry.commit)))
        {
            return Err(Error::Invalid(
                "reported checkouts differ from frozen repositories",
            ));
        }
        Ok(())
    }
}

pub(crate) const INVALID_REPOSITORY_DECLARATION: &str =
    "launch repositories require absolute local paths and explicit references";
const REPOSITORY_LOOKUP_FAILED: &str = "declared local repository or reference is unavailable";

pub(crate) enum Admission {
    Replay(i64),
    Pending(Box<AdmissionPlan>),
}

pub(crate) struct AdmissionPlan {
    pub(super) run: Uuid,
    execution: Uuid,
    // The pending run row already pins the launch and its reservation.
    repositories: Vec<ResolvedRepository>,
}

impl AdmissionPlan {
    pub(crate) fn needs_lookup(&self) -> bool {
        !self.repositories.is_empty()
    }

    pub(crate) fn resolve_repositories(&self) -> Result<Vec<FrozenRepository>> {
        let deadline = Instant::now() + shunt::workspace::GIT_LOOKUP_TIMEOUT;
        self.repositories
            .iter()
            .map(|entry| {
                let reference = entry
                    .repository
                    .reference
                    .as_ref()
                    .ok_or(Error::InvalidActivity)?;
                let repository = Repository::local_context_until(
                    (&entry.repository.source).into(),
                    reference.clone(),
                    deadline,
                )
                .map_err(|_| Error::Conflict(REPOSITORY_LOOKUP_FAILED))?;
                Ok(FrozenRepository {
                    name: entry.name.clone(),
                    source: entry.source.clone(),
                    checkout_dir: entry.repository.checkout_dir.clone(),
                    repository,
                })
            })
            .collect()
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

fn local_repositories(context: &ResolvedLaunchContext) -> Result<&[ResolvedRepository]> {
    if context.repositories.iter().all(|entry| {
        Path::new(&entry.repository.source).is_absolute() && entry.repository.reference.is_some()
    }) {
        Ok(&context.repositories)
    } else {
        Err(Error::Conflict(INVALID_REPOSITORY_DECLARATION))
    }
}

// Reuse launch precedence and repository validation without decoding other
// context kinds or probing Git during offer selection.
pub(super) fn repository_selection_valid(
    db: &Connection,
    project: &str,
    state: &str,
    cutoff: i64,
) -> Result<bool> {
    let LaunchContextOutcome::Resolved(resolved) =
        context::resolve_repository_context(db, project, parse_id(state)?, cutoff)?
    else {
        return Ok(false);
    };
    Ok(local_repositories(&resolved).is_ok())
}

fn matches_repositories(declared: &[ResolvedRepository], frozen: &[FrozenRepository]) -> bool {
    declared.len() == frozen.len()
        && declared.iter().zip(frozen).all(|(entry, frozen)| {
            frozen.name == entry.name
                && frozen.source == entry.source
                && frozen.checkout_dir == entry.repository.checkout_dir
                && frozen.repository.path == Path::new(&entry.repository.source)
                && entry.repository.reference.as_deref() == Some(&frozen.repository.revision)
                && frozen.repository.valid_frozen_commit()
        })
}

pub(crate) fn verify_repository_context(
    db: &Connection,
    run: &str,
    launch: &AgentLaunch,
    cutoff: Option<i64>,
    pre_start_high_water: Option<i64>,
) -> anyhow::Result<()> {
    if let Some(cutoff) = cutoff.filter(|_| launch.admitted_at.is_some()) {
        anyhow::ensure!(
            pre_start_high_water == Some(cutoff),
            "inconsistent frozen repository activity cutoff"
        );
        let context = resolve_inputs(db, run, cutoff, launch)?;
        anyhow::ensure!(
            matches_repositories(local_repositories(&context)?, &launch.repositories),
            "inconsistent frozen repository context"
        );
    } else {
        anyhow::ensure!(
            launch.admitted_at.is_none()
                && cutoff.is_none()
                && launch.repositories.is_empty()
                && launch.briefing_revision.is_none(),
            "inconsistent frozen repository context"
        );
    }
    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct AgentInputs {
    pub launch: AgentLaunch,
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
    cutoff: i64,
    launch: &AgentLaunch,
) -> Result<ResolvedLaunchContext> {
    let (project_id, state_id) = agent_scope(db, run)?;
    // Project and state belong to the immutable run scope. Names come from the
    // archived definition pinned by this launch, never the current head.
    let briefing = launch
        .briefing_revision
        .map(|revision| -> Result<_> {
            let (workflow_id, workflow, state) =
                archived_names(db, &state_id.to_string(), launch.workflow_revision)?;
            RunBriefing::render(
                revision,
                &project_id,
                &workflow_id,
                &workflow,
                &state_id.to_string(),
                &state,
            )
            .map_err(Error::Invalid)
        })
        .transpose()?;
    let resolved = context::resolve_launch_context(
        db,
        &context::LaunchContextQuery {
            project_id,
            state_id,
            activity_sequence: cutoff,
            bounds: LaunchBounds::default(),
        },
        briefing,
    )?;
    match resolved {
        LaunchContextOutcome::Held(
            shunt::context::LaunchContextHold::RequiredInstructionsExceedBound {
                limit_bytes,
                required_bytes,
            },
        ) => Err(Error::LaunchInstructionLimit {
            limit_bytes,
            required_bytes,
        }),
        LaunchContextOutcome::Held(
            shunt::context::LaunchContextHold::LaunchInputExceedsBound { detail },
        ) if detail == "required prompts exceed launch count limit" => Err(Error::Conflict(
            "required launch context exceeds the prompt count limit",
        )),
        LaunchContextOutcome::Held(_) => Err(Error::Conflict(
            "required launch context exceeds its supported bounds",
        )),
        LaunchContextOutcome::Resolved(resolved) => Ok(resolved),
    }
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

fn claimed_workflow_issue(
    db: &Connection,
    project: &str,
    (reference, selected): (&str, Option<&str>),
) -> Result<String> {
    if selected.is_some_and(|selected| selected != project && selected != AUTO_PROJECT_ID) {
        return Err(Error::Missing);
    }
    Ok(issues::resolve_project_path_issue(db, project, reference)?.to_string())
}

impl Store {
    pub(super) fn repository_hold(
        &self,
        db: &Connection,
        project: &str,
        state: &str,
    ) -> Result<Option<&'static str>> {
        let LaunchContextOutcome::Resolved(context) = context::resolve_repository_context(
            db,
            project,
            parse_id(state)?,
            activity::high_water(db)?,
        )?
        else {
            return Ok(Some("repository_declaration_invalid"));
        };
        let entries = match local_repositories(&context) {
            Ok(entries) => entries,
            Err(_) => return Ok(Some("repository_declaration_invalid")),
        };
        let Some((id, sources)) = &self.repository_lookup_failure else {
            return Ok(None);
        };
        if !sources.iter().eq(entries.iter().map(|entry| &entry.source)) {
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

    #[cfg(test)]
    pub(super) fn register_agent(
        &mut self,
        key: &str,
        request: Uuid,
        scope: (&str, &str, &str),
        group: &str,
        pickup: impl FnOnce((&Transaction<'_>, &str)) -> Result<()>,
    ) -> Result<Uuid> {
        self.reserve_agent(key, request, scope, |tx, runner| {
            pickup((tx, scope.0))?;
            if !dispatch::Reservation::read(tx, runner)?.is_empty() {
                return Err(Error::Conflict("runner slot is occupied"));
            }
            Ok((
                FIXED_CHOICE,
                group,
                shunt::runner_declaration::LOCAL_COMMAND_HARNESS,
            ))
        })
        .map(|assignment| assignment.run_id)
    }

    // Select and freeze capacity inside the transaction. Live exact retries use
    // the original assignment even when current settings have changed.
    pub(super) fn reserve_agent<'a>(
        &mut self,
        key: &str,
        request: Uuid,
        (project, workflow, state): (&str, &str, &str),
        pickup: impl FnOnce(
            &Transaction<'_>,
            Uuid,
        ) -> Result<(shunt::routing::ModelEffort<'a>, &'a str, &'a str)>,
    ) -> Result<Assignment> {
        let credential = runner_registry::authenticate(&self.db, &self.keys, key)?;
        if credential.retired {
            return Err(Error::Unauthorized);
        }
        let runner_id = credential.runner;
        let runner = runner_id.to_string();
        let now = (self.clock)();
        self.sweep_at(now)?;
        let backoff_now = self.runner_backoff_now();
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let runner_user = runner_registry::active_user(&tx, runner_id)?;
        let previous = tx
            .query_row(
                "SELECT id, agent_workflow=?2 AND agent_state=?3 AND agent_project=?6 AND runner_credential=?7,
                    recovery IS NULL AND finish IS NULL, launch, capacity_group
             FROM runs WHERE runner=?4 AND agent_launch_request=?1 AND seed_id=?5",
                params![
                    request.to_string(),
                    workflow,
                    state,
                    runner,
                    self.keys.fingerprint(),
                    project,
                    credential.generation,
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, bool>(1)?,
                        row.get::<_, bool>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                },
            )
            .optional()?;
        if let Some((id, exact, live, launch, profile)) = previous {
            return if exact && live {
                let run_id = parse_id(&id)?;
                let launch: AgentLaunch = serde_json::from_str(&launch)?;
                let (project, workflow, state) =
                    assignment_names(&tx, project, state, launch.workflow_revision)?;
                Ok(Assignment {
                    run_id,
                    run_key: self.keys.issue(run_id),
                    model: launch.model,
                    effort: launch.effort,
                    profile,
                    project,
                    workflow,
                    state,
                })
            } else {
                Err(Error::Conflict(
                    "launch request changed or is no longer live",
                ))
            };
        }
        restore::allow_work(&tx)?;
        runner_pickup::allow_pickup(&tx, runner_id)?;
        runner_backoff::allow_fresh_launch(&tx, runner_id, backoff_now)?;
        let workflow_revision = tx
            .query_row(
                "SELECT revision FROM current_workflow_states
                 WHERE workflow_id=? AND id=? AND kind='active'",
                params![workflow, state],
                |row| row.get::<_, u32>(0),
            )
            .optional()?
            .ok_or(Error::Conflict("agent requires an active workflow state"))?;
        let (pair, group, harness) = pickup(&tx, runner_id)?;
        let runner_name = runner_registry::configured_name(&tx, runner_id)?;
        let id = Uuid::new_v4();
        let launch = serde_json::to_string(&AgentLaunch {
            repositories: Vec::new(),
            harness: harness.into(),
            runner_name,
            model: pair.model.into(),
            effort: pair.effort.into(),
            workflow_revision,
            admitted_at: None,
            briefing_revision: None,
        })?;
        tx.execute(
            "INSERT INTO runs(id,runner,seed_id,launch,assignment_deadline,agent_launch_request,agent_workflow,agent_state,agent_project,capacity_group,runner_user,runner_credential)
             VALUES(?,?,?,?,?,?,?,?,?,?,?,?)",
            params![id.to_string(), runner, self.keys.fingerprint(), launch, now + recovery::GRACE,
                request.to_string(), workflow, state, project, group,
                runner_user, credential.generation],
        )?;
        tx.execute(
            "INSERT INTO activity(kind,actor,run_id,timestamp,project_id)
             VALUES('agent_registered',?,?,?,?)",
            params![runner, id.to_string(), now, project],
        )?;
        let (project, workflow, state) = assignment_names(&tx, project, state, workflow_revision)?;
        tx.commit()?;
        Ok(Assignment {
            run_id: id,
            run_key: self.keys.issue(id),
            model: pair.model.into(),
            effort: pair.effort.into(),
            profile: group.into(),
            project,
            workflow,
            state,
        })
    }

    pub(super) fn registered_capability(
        db: &Connection,
        run: &str,
    ) -> Result<(String, String, String, String)> {
        Ok(db.query_row(
            "SELECT json_extract(launch,'$.model'), json_extract(launch,'$.effort'),
                    json_extract(launch,'$.harness'), capacity_group FROM runs WHERE id=?",
            [run],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?)
    }

    pub(crate) fn plan_registered_admission(
        &mut self,
        run: Uuid,
        key: &str,
        execution: Uuid,
    ) -> Result<Admission> {
        let connections = self.connections.clone();
        self.plan_agent_admission(run, key, execution, |db, id| {
            let runner = runner_registry::run_runner(db, id)?;
            let connection = connections
                .get(&runner)
                .ok_or(Error::CapabilityUnavailable)?;
            agent_work::allow_declared_scope(db, connection, id)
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
        runner_registry::active_user(&self.db, runner_registry::run_runner(&self.db, &id)?)?;
        runner_registry::require_live_generation(&self.db, &id)?;
        let (cutoff, stored) =
            pending_admission(&self.db, &id, self.keys.fingerprint(), execution)?;
        if let Some(cutoff) = cutoff {
            return Ok(Admission::Replay(cutoff));
        }
        restore::allow_work(&self.db)?;
        let runner = runner_registry::run_runner(&self.db, &id)?;
        runner_pickup::allow_pickup(&self.db, runner)?;
        runner_backoff::allow_launch(&self.db, runner, self.runner_backoff_now())?;
        check_fresh(&self.db, &id)?;
        let mut launch: AgentLaunch = serde_json::from_str(&stored)?;
        launch.briefing_revision = Some(CURRENT_REVISION);
        let context = resolve_inputs(&self.db, &id, activity::high_water(&self.db)?, &launch)?;
        Ok(Admission::Pending(Box::new(AdmissionPlan {
            run,
            execution,
            repositories: local_repositories(&context)?.to_vec(),
        })))
    }

    pub(super) fn finish_agent_admission(
        &mut self,
        plan: AdmissionPlan,
        key: &str,
        repositories: Result<Vec<FrozenRepository>>,
        check: impl FnOnce(&Transaction<'_>) -> Result<()>,
    ) -> Result<i64> {
        if !self.keys.valid_run(plan.run, key) {
            return Err(Error::Unauthorized);
        }
        let now = (self.clock)();
        self.sweep_at(now)?;
        let backoff_now = self.runner_backoff_now();
        let id = plan.run.to_string();
        let seed = self.keys.fingerprint();
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        runner_registry::require_live_generation(&tx, &id)?;
        // Return a concurrent exact admission before interpreting its rival lookup.
        let (cutoff, stored) = pending_admission(&tx, &id, seed, plan.execution)?;
        if let Some(cutoff) = cutoff {
            return Ok(cutoff);
        }
        restore::allow_work(&tx)?;
        let runner = runner_registry::run_runner(&tx, &id)?;
        runner_pickup::allow_pickup(&tx, runner)?;
        runner_backoff::allow_fresh_launch(&tx, runner, backoff_now)?;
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
        launch.briefing_revision = Some(CURRENT_REVISION);
        let resolved = resolve_inputs(&tx, &id, cutoff, &launch)?;
        if local_repositories(&resolved)? != plan.repositories {
            return Err(Error::Conflict(
                "repository context changed during admission",
            ));
        }
        if !launch.repositories.is_empty() {
            return Err(Error::InvalidActivity);
        }
        if matches!(repositories, Err(Error::Conflict(REPOSITORY_LOOKUP_FAILED))) {
            self.repository_lookup_failure = Some((
                plan.run,
                plan.repositories
                    .iter()
                    .map(|entry| entry.source.clone())
                    .collect(),
            ));
        }
        let repositories = repositories?;
        if !matches_repositories(&plan.repositories, &repositories) {
            return Err(Error::InvalidActivity);
        }
        launch.repositories = repositories;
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
                let repository = plan.resolve_repositories();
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
        let now = (self.clock)();
        let state = self.profile_backoff.clone();
        let mut backoffs = state.lock()?;
        let mut committed_profile = None;
        let claim = self.agent_transaction(run, key, execution, |tx, run| {
            let issue = request.issue.to_string();
            execution_access::require_run_consent(tx, run, &issue)?;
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
            runner_pickup::allow_pickup(tx, runner_registry::run_runner(tx, run)?)?;
            let observed = tx.query_row(
                "SELECT r.agent_project,i.workflow_id,h.revision,i.workflow_state,p.revision,i.state_entry_version
                 FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id
                 JOIN runs r ON r.id=?1 CROSS JOIN routing_policy p
                 WHERE i.id=?2 AND i.version=?3 AND i.manually_parked=0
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
            claim_event_at(tx, "issue_claimed", &id.to_string(), None, Some(now))?;
            if super::agent_routes::withdraw(tx, request.issue)?.is_some() {
                event(tx, "route_exited", "server", &issue, Some(run))?;
            }
            committed_profile = Some(profile_backoff::run_profile(tx, run)?);
            Ok(id)
        })?;
        if let Some((runner, profile)) = committed_profile {
            backoffs.clear(runner, &profile);
        }
        Ok(claim)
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

    #[cfg(test)]
    pub(crate) fn issue_claim_action(
        &mut self,
        run: Uuid,
        key: &str,
        execution: Uuid,
        issue: Uuid,
        action: &str,
        body: TakeClaimAction,
    ) -> Result<ActionReceipt> {
        self.issue_claim_action_reference(
            run,
            key,
            execution,
            (&issue.to_string(), None),
            action,
            body,
        )
    }

    pub(crate) fn issue_claim_action_reference(
        &mut self,
        run: Uuid,
        key: &str,
        execution: Uuid,
        reference: (&str, Option<&str>),
        action: &str,
        body: TakeClaimAction,
    ) -> Result<ActionReceipt> {
        self.agent_transaction(run, key, execution, |tx, run| {
            let (project, _) = agent_scope(tx, run)?;
            let issue = claimed_workflow_issue(tx, &project, reference)?;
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

    #[cfg(test)]
    pub(crate) fn issue_claim_workflow(
        &mut self,
        run: Uuid,
        key: &str,
        execution: Uuid,
        issue: Uuid,
    ) -> Result<ClaimWorkflow> {
        self.issue_claim_workflow_reference(run, key, execution, (&issue.to_string(), None))
    }

    pub(crate) fn issue_claim_workflow_reference(
        &mut self,
        run: Uuid,
        key: &str,
        execution: Uuid,
        reference: (&str, Option<&str>),
    ) -> Result<ClaimWorkflow> {
        self.agent_transaction(run, key, execution, |tx, run| {
            let (project, _) = agent_scope(tx, run)?;
            let issue = claimed_workflow_issue(tx, &project, reference)?;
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
        runner_registry::require_live_generation(&tx, &run)?;
        let live: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs a JOIN runners r ON r.id=a.runner
                JOIN instance_users u ON u.id=r.owner AND u.active=1
                WHERE a.id=? AND a.issue_id IS NULL AND a.execution_id=?
                AND a.seed_id=? AND a.recovery IS NULL AND a.finish IS NULL)",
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
    execution_access::require_run_consent(tx, run, issue)?;
    tx.query_row(
        "SELECT c.id FROM claims c JOIN issues i ON i.id=c.issue_id
         WHERE c.issue_id=? AND c.run_id=? AND c.outcome IS NULL
           AND c.state_entry=i.state_entry_version AND i.manually_parked=0",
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
        "SELECT c.issue_id,c.outcome,c.action_intent,c.action_receipt,(c.state_entry IS i.state_entry_version AND i.manually_parked=0),h.revision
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
    let (issue, version): (String, i64) = tx
        .query_row(
            "SELECT i.id,i.version FROM claims c JOIN issues i ON i.id=c.issue_id
         WHERE c.id=? AND c.run_id=? AND c.outcome IS NULL
           AND c.state_entry=i.state_entry_version AND i.manually_parked=0",
            params![claim, run],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or(Error::Unauthorized)?;
    execution_access::require_run_consent(tx, run, &issue)?;
    Ok((issue, version))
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
           count(*) FILTER (WHERE a.kind IN ('local_stop_verified','local_stop_assumed')) AS stops,
           min(a.sequence) FILTER (WHERE a.kind IN ('local_stop_verified','local_stop_assumed') AND a.actor=r.runner
               AND a.issue_id IS NULL AND a.claim_id IS NULL
               AND a.sequence>r.settlement_sequence) AS stopped
    FROM activity a JOIN lifecycle_runs r ON r.id=a.run_id
    WHERE a.kind IN ('agent_registered','agent_started','local_stop_verified','local_stop_assumed')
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
        OR (CASE WHEN r.finished THEN terminal.actor IS r.id
            WHEN r.recovery='cancelled' THEN terminal.actor IN
                 ('user',(SELECT owner FROM runners WHERE id=r.runner))
            ELSE terminal.actor IS 'server' END) IS NOT TRUE
    ))
    OR (CASE WHEN r.execution_id IS NOT NULL AND NOT r.stop_pending
        THEN e.stops=1 AND e.stopped IS NOT NULL ELSE coalesce(e.stops,0)=0 END) IS NOT TRUE";

// The open and close events delimit the authority carried by the exact claim.
pub(crate) const CLAIM_LIFETIMES: &str = "
             SELECT a.claim_id,
                    count(*) FILTER (WHERE a.kind='issue_claimed') AS starts,
                    min(a.sequence) FILTER (WHERE a.kind='issue_claimed'
                        AND a.actor=c.run_id AND a.issue_version=c.observed_version) AS opened,
                    count(*) FILTER (WHERE a.kind<>'issue_claimed') AS ends,
                    min(a.sequence) FILTER (WHERE a.kind=CASE c.outcome
                        WHEN 'transitioned' THEN 'issue_transitioned'
                        WHEN 'handed_off' THEN 'claim_handoff_confirmed'
                        WHEN 'revoked' THEN 'claim_revoked'
                        WHEN 'expired' THEN 'claim_expired'
                        WHEN 'stalled' THEN 'claim_stalled' END) AS closed
             FROM activity a JOIN claims c ON c.id=a.claim_id
             WHERE a.kind IN ('issue_claimed','issue_transitioned','claim_handoff_confirmed',
                              'claim_revoked','claim_expired','claim_stalled')
               AND a.run_id=c.run_id AND a.issue_id=c.issue_id
             GROUP BY a.claim_id";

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
    claim_event_at(tx, kind, claim, actor, None)
}

fn claim_event_at(
    tx: &Transaction<'_>,
    kind: &str,
    claim: &str,
    actor: Option<&str>,
    timestamp: Option<i64>,
) -> Result<()> {
    tx.execute(
        "INSERT INTO activity(kind, actor, issue_id, run_id, claim_id, workflow_state, issue_version, timestamp)
         SELECT ?1,coalesce(?3,c.run_id),c.issue_id,c.run_id,c.id,i.workflow_state,i.version,coalesce(?4,unixepoch()) FROM claims c
         JOIN issues i ON i.id=c.issue_id WHERE c.id=?2", params![kind,claim,actor,timestamp],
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
    runner: Uuid,
    run: Uuid,
    report: &OwnershipReport,
    now: i64,
) -> Result<Option<(Directive, bool)>> {
    let run = run.to_string();
    let Some((execution, active, stop, recovered, member_active)): Option<(Option<String>, bool, bool, bool, bool)> = tx
        .query_row(
            "SELECT execution_id,finish IS NULL AND recovery IS NULL,stop_pending,recovery IS NOT NULL,u.active
         FROM runs r JOIN instance_users u ON u.id=r.runner_user WHERE r.id=? AND r.runner=? AND r.issue_id IS NULL",
            params![run, runner.to_string()],
            |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?)),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let expired = recovery::expire(tx, now)?;
    if expired {
        // Expiry may have changed this run. Read the post-expiry state before
        // deciding whether to renew or settle its execution.
        return observe(tx, runner, parse_id(&run)?, report, now)
            .map(|result| result.map(|(directive, _)| (directive, true)));
    }
    let Some(execution) = execution else {
        let directive = if !member_active || !active || restore::identity(tx)?.is_some() {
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
        if !member_active || recovered || restore::identity(tx)?.is_some() {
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
        run_event(tx, "local_stop_verified", &runner.to_string(), &run)?;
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

#[cfg(test)]
pub(super) fn is_agent(db: &Connection, run: Uuid) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runs WHERE id=? AND issue_id IS NULL)",
        [run.to_string()],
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
        self.with_agent_launch(run, key, execution, |tx, launch, cutoff| {
            let context = resolve_inputs(tx, &run.to_string(), cutoff, &launch)?;
            Ok(AgentInputs {
                launch,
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
            if chunk.sequence == 0 || chunk.sequence > LOG_CHUNK_COUNT_LIMIT || chunk.text.len() > LOG_LIMIT {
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
            let used: usize = tx.query_row(
                "SELECT coalesce(sum(length(CAST(json_extract(chunk, '$.text') AS BLOB))),0) FROM run_logs WHERE run_id=?",
                [id],
                |row| row.get(0),
            )?;
            if used.saturating_add(chunk.text.len()) > 2 * LOG_LIMIT {
                return Err(Error::Invalid("run log storage budget exceeded"));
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
        let state = self.profile_backoff.clone();
        let mut backoffs = state.lock()?;
        let now = self.runner_backoff_now();
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = run.to_string();
        runner_registry::require_settlement_generation(&tx, &id)?;
        let (launch, prior, receipt): (String, Option<String>, Option<String>) = tx
            .query_row(
                "SELECT r.launch,r.finish,r.receipt FROM runs r JOIN instance_users u ON u.id=r.runner_user
             WHERE r.id=? AND r.issue_id IS NULL AND r.execution_id=? AND r.seed_id=?
             AND r.recovery IS NULL AND u.active=1",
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
        let failed_profile = if !matches!(report.process, ProcessResult::Exited { code: 0, .. })
            && !tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM claims WHERE run_id=?)",
                [&id],
                |r| r.get::<_, bool>(0),
            )? {
            Some(profile_backoff::run_profile(&tx, &id)?)
        } else {
            None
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
        if let Some((runner, profile)) = failed_profile {
            backoffs.fail(runner, profile, now);
        }
        Ok(Settlement {
            receipt,
            recorded: true,
        })
    }

    pub(crate) fn agent_history(&self, user: &str, run: Uuid) -> Result<AgentHistory> {
        let principal = execution_access::direct_principal(&self.db, &self.keys, user)?;
        let id = run.to_string();
        let run_record = self.db.query_row(
            "SELECT agent_workflow,agent_state,agent_activity_cutoff,receipt,recovery,stop_pending,
                    settlement_sequence,execution_id IS NOT NULL,runner,
                    json_extract(launch,'$.model'),json_extract(launch,'$.effort'),
                    json_extract(launch,'$.workflow_revision'),launch,agent_project,capacity_group
             FROM runs WHERE id=? AND issue_id IS NULL AND runner IN (SELECT id FROM runners WHERE owner=?)",
            params![id,principal.id()],
            |row| Ok((
                row.get::<_,String>(0)?, row.get::<_,String>(1)?, row.get::<_,Option<i64>>(2)?,
                row.get::<_,Option<String>>(3)?, row.get::<_,Option<String>>(4)?, row.get::<_,bool>(5)?,
                row.get::<_,Option<i64>>(6)?, row.get::<_,bool>(7)?, row.get::<_,String>(8)?,
                row.get::<_,String>(9)?, row.get::<_,String>(10)?, row.get::<_,u32>(11)?, row.get::<_,String>(12)?, row.get::<_,String>(13)?, row.get::<_,String>(14)?,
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
            profile,
        ) = run_record;
        let launch: AgentLaunch = serde_json::from_str(&launch)?;
        let launch_context = cutoff
            .map(|cutoff| resolve_inputs(&self.db, &id, cutoff, &launch))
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
            repositories: launch.repositories,
            runner,
            runner_name: launch.runner_name,
            profile,
            harness: launch.harness,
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
        assert!(launch.repositories.is_empty());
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
        assert!(
            expect_pending(&mut store)?
                .resolve_repositories()?
                .is_empty()
        );
        let mut global = repository_fixture_item(SIBLING, &configured, Some("main"));
        global.scope = ContextScope::Global;
        store.owner_context_put("test-user", None, global)?;
        let inherited = expect_pending(&mut store)?.resolve_repositories()?;
        assert_eq!(inherited.len(), 1);
        assert_eq!(inherited[0].repository.path, configured);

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
        let unresolved = missing.resolve_repositories();
        assert!(matches!(unresolved, Err(Error::Conflict(_))));
        assert!(matches!(
            store.finish_agent_admission(missing, &key, unresolved, |_| Ok(())),
            Err(Error::Conflict(_))
        ));
        assert_pending(&store)?;

        update(&mut store, &mut edit, 2, "main")?;
        let stale = expect_pending(&mut store)?;
        let previous_lookup = stale.resolve_repositories();
        let winner = update(&mut store, &mut edit, 3, "HEAD")?;
        assert!(matches!(
            store.finish_agent_admission(stale, &key, previous_lookup, |_| Ok(())),
            Err(Error::Conflict(
                "repository context changed during admission"
            ))
        ));
        assert_pending(&store)?;

        let mismatched = expect_pending(&mut store)?;
        assert!(matches!(
            store.finish_agent_admission(mismatched, &key, Ok(vec![]), |_| Ok(())),
            Err(Error::InvalidActivity)
        ));
        assert_pending(&store)?;

        let current = expect_pending(&mut store)?;
        let repository = current.resolve_repositories();
        let cutoff = store.finish_agent_admission(current, &key, repository, |_| Ok(()))?;
        let inputs = store.agent_inputs(run, &key, execution)?;
        let commit = Repository::local(declared.clone(), "main".into())?.commit;
        assert_eq!(inputs.activity_cutoff, cutoff);
        assert_eq!(inputs.context.project_id, SIBLING);
        let checkout = &inputs.launch.repositories[0].repository;
        assert_eq!(checkout.path, declared);
        assert_eq!(checkout.commit, commit);
        assert_eq!(checkout.revision, "HEAD");
        let provenance = &inputs.launch.repositories[0];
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
