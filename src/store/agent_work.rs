//! Store adapter for state-agent pickup.
use super::agent_routes::{self, Evaluated, Evaluation, Hold, Published, RouteView};
use super::*;
use shunt::claim_lifecycle::{IssueStatus, STALL_LIMIT};
use shunt::routing::ModelEffort;
use shunt::runner_declaration::{Declaration, RunnerConnection};
use shunt_policy::Destination;
use std::collections::BTreeMap;

pub(crate) const PROJECT: &str = "default";

mod scheduling;
pub(crate) use scheduling::{Rank, RankedOffer};

pub(crate) enum GlobalRanking {
    Local,
    NoOffer,
    Winner(Rank),
}

fn permits_agent(declaration: &Declaration, project: &str, workflow: &str, state: &str) -> bool {
    if !declaration.has_profiles() && declaration.enabled_agents().is_none() {
        return project == PROJECT;
    }
    declaration.permits_agent(project, workflow, state)
}

pub(super) fn registered_scope(db: &Connection, run: &str) -> Result<(String, String, String)> {
    Ok(db.query_row(
        "SELECT agent_project,agent_workflow,agent_state FROM runs WHERE id=?",
        [run],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?)
}

fn pair_allowed(
    db: &Connection,
    run: &str,
    project: &str,
    state: &str,
    connection: Option<&RunnerConnection>,
) -> Result<bool> {
    let (model, effort, harness, profile) = Store::registered_capability(db, run)?;
    let pair = ModelEffort {
        model: &model,
        effort: &effort,
    };
    Ok(agent_settings::allows_pair(db, project, state, pair)?
        && connection.is_none_or(|connection| {
            connection.declaration().is_some_and(|declaration| {
                declaration.permits_profile(&profile, pair, &harness, project)
            })
        }))
}

fn available_pairs<'a>(
    connection: &'a RunnerConnection,
    project: &str,
    charges: &[shunt::runner_declaration::Charge<'_>],
) -> Vec<ModelEffort<'a>> {
    let mut pairs: Vec<_> = connection
        .available_for_project(project, charges)
        .map(|capability| capability.pair)
        .collect();
    pairs.sort_unstable();
    pairs.dedup();
    pairs
}

pub(super) fn allow_declared_scope(
    db: &Connection,
    connection: &shunt::runner_declaration::RunnerConnection,
    run: &str,
) -> Result<()> {
    let (project, workflow, state) = registered_scope(db, run)?;
    if !pair_allowed(db, run, &project, &state, Some(connection))? {
        return Err(Error::CapabilityUnavailable);
    }
    if !connection
        .declaration()
        .is_some_and(|d| permits_agent(d, &project, &workflow, &state))
    {
        return Err(Error::CapabilityUnavailable);
    }
    project_pause::allow_pickup(db, &project)?;
    let runner = runner_registry::run_runner(db, run)?;
    if !has_eligible_work_for_run(db, run, &project, &workflow, &state, runner)? {
        return Err(Error::CapabilityUnavailable);
    }
    Ok(())
}

// Agent pickup, actor route validity and retry resume share these gates.
pub(super) const ACTIVE_UNHELD: &str = "s.kind='active' AND i.duplicate_of IS NULL
    AND NOT EXISTS(SELECT 1 FROM claims c WHERE c.issue_id=i.id AND c.outcome IS NULL)
    AND NOT EXISTS(SELECT 1 FROM direct_blockers b WHERE b.dependent=i.id AND NOT b.complete AND NOT b.withdrawn)";

pub(super) fn ready_predicate() -> String {
    format!(
        "{ACTIVE_UNHELD} AND i.manually_parked=0 AND i.strikes<{}",
        STALL_LIMIT.get()
    )
}

#[derive(Debug, serde::Deserialize, serde::Serialize, ts_rs::TS)]
#[serde(deny_unknown_fields)]
pub(crate) struct Candidate {
    pub issue: Uuid,
    pub number: i64,
    pub version: i64,
}

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
pub(crate) struct Availability {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    pub generation: Uuid,
    pub project_id: String,
    pub workflow: String,
    pub state: String,
}

#[derive(serde::Deserialize, serde::Serialize, Clone)]
pub(crate) struct Register {
    pub request: Uuid,
    pub available: Availability,
}

#[derive(serde::Deserialize, serde::Serialize)]
pub(crate) struct Claim {
    pub execution_id: Uuid,
    pub request: Uuid,
    pub candidate: Candidate,
}

#[derive(serde::Deserialize, serde::Serialize)]
pub(crate) struct Act {
    pub execution_id: Uuid,
    pub action: String,
    pub body: TakeClaimAction,
}

pub(super) fn route_status(tx: &Transaction<'_>, issue: Uuid) -> Result<IssueStatus> {
    let ready: bool = tx.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM issues i JOIN current_workflow_states s
         ON (s.workflow_id,s.id)=(i.workflow_id,i.workflow_state) WHERE i.id=? AND {})",
            ready_predicate()
        ),
        [issue.to_string()],
        |row| row.get(0),
    )?;
    Ok(if ready {
        IssueStatus::Ready
    } else {
        IssueStatus::Blocked
    })
}

fn next_destination_sql() -> String {
    format!(
        "SELECT i.id FROM issues i JOIN current_workflow_states s ON (s.workflow_id,s.id)=(i.workflow_id,i.workflow_state)
        JOIN routing_policy p ON p.singleton=1 LEFT JOIN agent_routes r ON r.issue_id=i.id
        WHERE i.project_id=?1 AND {} AND p.source IS NOT NULL AND (r.issue_id IS NULL OR
        (r.issue_version,r.state_entry_version,r.project_id,r.workflow_id,r.state_id,r.workflow_revision,r.policy_revision)
        IS NOT (i.version,i.state_entry_version,i.project_id,i.workflow_id,i.workflow_state,s.revision,p.revision))
        ORDER BY i.number LIMIT 1",
        ready_predicate()
    )
}

fn candidate_sql(projection: &str, source: &str, scope: &str, limit: usize) -> String {
    ordered_candidates(projection, source, scope, "i.number", limit)
}

fn ordered_candidates(
    projection: &str,
    source: &str,
    scope: &str,
    order: &str,
    limit: usize,
) -> String {
    format!(
        "SELECT {projection}
         FROM {source} JOIN current_workflow_states s ON (s.workflow_id,s.id)=(i.workflow_id,i.workflow_state)
         JOIN agent_routes r ON r.issue_id=i.id JOIN routing_policy p ON p.singleton=1
         WHERE {} AND i.project_id=?1 AND r.project_id=i.project_id
         AND r.outcome='agent' AND p.source IS NOT NULL
         AND (r.issue_version,r.state_entry_version,r.workflow_id,r.state_id,r.workflow_revision,r.policy_revision)
           =(i.version,i.state_entry_version,i.workflow_id,i.workflow_state,s.revision,p.revision)
         {scope}
         ORDER BY {order} LIMIT {limit}",
         ready_predicate()
    )
}

const CONSENT_SOURCE: &str = "issue_runner_opt_ins opt INDEXED BY issue_runner_pickup CROSS JOIN issues i ON i.id=opt.issue_id";

fn opt_in_candidates(scope: &str, limit: usize) -> String {
    ordered_candidates(
        "i.id,i.number,i.version",
        CONSENT_SOURCE,
        scope,
        "opt.issue_number",
        limit,
    )
}

#[cfg(test)]
fn candidates(
    db: &Connection,
    project: &str,
    workflow: Option<&str>,
    state: Option<&str>,
    user: Option<&str>,
) -> Result<Vec<Candidate>> {
    candidates_for_pair(db, project, workflow, state, user, None, 32)
}

fn candidates_for_pair(
    db: &Connection,
    project: &str,
    workflow: Option<&str>,
    state: Option<&str>,
    user: Option<&str>,
    pair: Option<ModelEffort<'_>>,
    limit: usize,
) -> Result<Vec<Candidate>> {
    let pair_filter = |m: usize, e: usize| {
        if pair.is_some() {
            format!(
                " AND EXISTS (SELECT 1 FROM json_each(r.pairs) rp WHERE rp.value->>'model'=?{m} AND rp.value->>'effort'=?{e})"
            )
        } else {
            String::new()
        }
    };
    let (sql, args): (String, Vec<&dyn rusqlite::ToSql>) = if user.is_some() {
        if workflow.is_none() || state.is_none() {
            return Err(Error::Invalid(
                "personal pickup requires a workflow and state",
            ));
        }
        let mut args: Vec<&dyn rusqlite::ToSql> = vec![&project, &workflow, &state, &user];
        if let Some(pair) = &pair {
            args.push(&pair.model);
            args.push(&pair.effort);
        }
        (
            opt_in_candidates(
                &format!(
                    "AND opt.project_id=?1 AND opt.workflow_id=?2 AND opt.state_id=?3 AND opt.user_id=?4{}",
                    pair_filter(5, 6)
                ),
                limit,
            ),
            args,
        )
    } else {
        let (source, mut scope) = match (workflow, state) {
            (Some(_), Some(_)) => (
                "issues i INDEXED BY issues_availability_tail",
                "AND i.workflow_id=?2 AND i.workflow_state=?3".to_owned(),
            ),
            _ => (
                "issues i INDEXED BY project_agent_candidates",
                "AND (?2 IS NULL OR i.workflow_id=?2) AND (?3 IS NULL OR i.workflow_state=?3)"
                    .to_owned(),
            ),
        };
        scope.push_str(&pair_filter(4, 5));
        let mut args: Vec<&dyn rusqlite::ToSql> = vec![&project, &workflow, &state];
        if let Some(pair) = &pair {
            args.push(&pair.model);
            args.push(&pair.effort);
        }
        (
            candidate_sql("i.id,i.number,i.version", source, &scope, limit),
            args,
        )
    };
    let mut query = db.prepare_cached(&sql)?;
    let rows = query.query_map(rusqlite::params_from_iter(args), |row| {
        Ok((row.get::<_, String>(0)?, row.get(1)?, row.get(2)?))
    })?;
    rows.map(|row| {
        let (issue, number, version) = row?;
        Ok(Candidate {
            issue: parse_id(&issue)?,
            number,
            version,
        })
    })
    .collect()
}

fn has_eligible_work_for_run(
    db: &Connection,
    run: &str,
    project: &str,
    workflow: &str,
    state: &str,
    runner: Uuid,
) -> Result<bool> {
    let (model, effort, _, _) = Store::registered_capability(db, run)?;
    let pair = ModelEffort {
        model: &model,
        effort: &effort,
    };
    let user = execution_access::runner_consent_user(db, runner)?;
    Ok(!candidates_for_pair(
        db,
        project,
        Some(workflow),
        Some(state),
        user.as_deref(),
        Some(pair),
        1,
    )?
    .is_empty())
}

#[cfg(test)]
pub(crate) const ACTOR_NAME: &str = integration_keys::ACTOR;

const ACTOR_ROUTE_PAGE: usize = 32;

#[derive(Default)]
pub(crate) struct ActorRouteScan {
    project_cutoff: Option<i64>,
    after_project: String,
    // Each project keeps its first turn's upper bound until the pass ends.
    // None marks a project exhausted for this pass.
    issue_pages: BTreeMap<String, Option<ActorIssuePage>>,
}

struct ActorIssuePage {
    after: i64,
    through: i64,
}

pub(crate) enum ActorRouteTurn {
    Done,
    Continue,
    Evaluate(String, Box<Evaluation>),
}

pub(super) fn actor_route(
    tx: &Transaction<'_>,
    issue: Uuid,
    project: &str,
    actor_name: &str,
) -> Result<Option<Uuid>> {
    if project_archive::archived(tx, project)? {
        return Ok(None);
    }
    Ok(
        match agent_routes::inspect(tx, issue, project, route_status(tx, issue)?)? {
            RouteView::Routed {
                decision,
                destination: Destination::ExternalActor { actor },
            } if actor == actor_name => Some(decision),
            RouteView::Routed {
                decision,
                destination: Destination::AnyActor,
            } => Some(decision),
            _ => None,
        },
    )
}

fn route_event(
    tx: &Transaction<'_>,
    issue: Uuid,
    kind: &str,
    membership: agent_routes::Membership,
) -> Result<()> {
    let actor = match membership.destination {
        Destination::ExternalActor { actor } => Some(actor),
        Destination::AnyActor => Some("*".into()),
        _ => None,
    };
    tx.execute(
        "INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version,route_actor)
         SELECT ?1,'server',id,?2,version,?3 FROM issues WHERE id=?4",
        params![kind, membership.state, actor, issue.to_string(),],
    )?;
    Ok(())
}

fn runner_projects(db: &Connection, d: &Declaration) -> Result<Vec<String>> {
    let mut projects = Vec::new();
    if d.has_profiles() {
        if d.profile_scopes().any(|scope| scope.project_id.is_none()) {
            projects = db
                .prepare_cached("SELECT id FROM projects")?
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
        } else {
            projects.extend(
                d.profile_scopes()
                    .filter_map(|scope| scope.project_id.clone()),
            );
        }
    } else if let Some(scopes) = d.enabled_agents() {
        projects.extend(scopes.iter().map(|scope| scope.project_id.clone()));
    } else {
        projects.push(PROJECT.into());
    }
    projects.sort_unstable_by(|a, b| (a != PROJECT, a).cmp(&(b != PROJECT, b)));
    projects.dedup();
    Ok(projects)
}

impl Store {
    pub(crate) fn active_runner_generation(&self, runner: Uuid, generation: Uuid) -> bool {
        self.connections
            .get(&runner)
            .and_then(RunnerConnection::revision)
            .is_some_and(|(id, _)| id == generation)
    }

    pub(crate) fn dispatch_projects(&self) -> Result<Vec<String>> {
        let mut projects = vec![PROJECT.to_owned()];
        for d in self
            .connections
            .values()
            .filter_map(RunnerConnection::declaration)
        {
            projects.extend(runner_projects(&self.db, d)?);
        }
        projects.sort_unstable_by(|a, b| (a != PROJECT, a).cmp(&(b != PROJECT, b)));
        projects.dedup();
        Ok(projects)
    }

    pub(crate) fn next_destination(&mut self, project: &str) -> Result<Option<Evaluation>> {
        let tx = self.db.transaction()?;
        if project_archive::archived(&tx, project)? {
            return Ok(None);
        }
        let next: Option<String> = tx
            .query_row(&next_destination_sql(), [project], |row| row.get(0))
            .optional()?;
        let Some(issue) = next else { return Ok(None) };
        let issue = parse_id(&issue)?;
        Self::observe_destination(&tx, issue, project)
    }

    pub(super) fn observe_destination(
        tx: &Transaction<'_>,
        issue: Uuid,
        project: &str,
    ) -> Result<Option<Evaluation>> {
        Ok(agent_routes::observe(
            tx,
            issue,
            project,
            IssueStatus::Ready,
            &issue_labels::read(tx, &issue.to_string())?,
            &json!({}),
        )?)
    }

    // One project gets one turn per pass, even when an earlier project has
    // a long ineligible prefix. Bound physical issue rows before readiness.
    pub(crate) fn next_actor_destination(
        &mut self,
        scan: &mut ActorRouteScan,
    ) -> Result<ActorRouteTurn> {
        let tx = self.db.transaction()?;
        let cutoff = match scan.project_cutoff {
            Some(value) => value,
            None => {
                let value = activity::high_water(&tx)?;
                scan.project_cutoff = Some(value);
                value
            }
        };
        let project: Option<String> = tx
            .query_row(
                "SELECT p.id FROM projects p WHERE p.id>?1 AND p.archived=0 AND EXISTS(
                 SELECT 1 FROM effective_actor_grant_projects g WHERE g.project_id=p.id
             ) AND EXISTS(
                 SELECT 1 FROM activity a WHERE a.project_id=p.id
                 AND a.project_default_workflow_revision=1 AND a.kind='project_created'
                 AND a.sequence<=?2
             ) ORDER BY p.id LIMIT 1",
                params![scan.after_project, cutoff],
                |row| row.get(0),
            )
            .optional()?;
        let Some(project) = project else {
            // A project can lose its last grant or be archived while a
            // bounded scan still has a saved page. That page can no longer
            // be reached by the project seek above, so retire it.
            let mut eligible = tx.prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM effective_actor_grant_projects g JOIN projects p
                 ON p.id=g.project_id WHERE p.id=? AND p.archived=0)",
            )?;
            for (project, page) in &mut scan.issue_pages {
                if page.is_some()
                    && !eligible.query_row([project.as_str()], |row| row.get::<_, bool>(0))?
                {
                    *page = None;
                }
            }
            if scan.issue_pages.values().any(Option::is_some) {
                scan.after_project.clear();
                return Ok(ActorRouteTurn::Continue);
            }
            return Ok(ActorRouteTurn::Done);
        };
        scan.after_project.clone_from(&project);
        let position = match scan.issue_pages.entry(project.clone()) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let through = tx.query_row(
                    "SELECT coalesce(max(number),0) FROM issues WHERE project_id=?",
                    [&project],
                    |row| row.get(0),
                )?;
                entry.insert(Some(ActorIssuePage { after: 0, through }))
            }
        };
        let Some(page) = position else {
            return Ok(ActorRouteTurn::Continue);
        };
        if project_archive::archived(&tx, &project)? {
            *position = None;
            return Ok(ActorRouteTurn::Continue);
        }
        let mut query = tx.prepare(&format!(
            "WITH page AS MATERIALIZED (
                 SELECT id,number FROM issues
                 WHERE project_id=?1 AND number>?2 AND number<=?3 ORDER BY number LIMIT ?4
             )
             SELECT page.id,page.number,EXISTS(
                 SELECT 1 FROM issues i JOIN current_workflow_states s
                   ON (s.workflow_id,s.id)=(i.workflow_id,i.workflow_state)
                 JOIN routing_policy p ON p.singleton=1
                 LEFT JOIN agent_routes r ON r.issue_id=i.id
                 WHERE i.id=page.id AND {} AND p.source IS NOT NULL AND (
                    r.issue_id IS NULL OR
                    (r.issue_version,r.state_entry_version,r.project_id,r.workflow_id,r.state_id,r.workflow_revision,r.policy_revision)
                      IS NOT (i.version,i.state_entry_version,i.project_id,i.workflow_id,i.workflow_state,s.revision,p.revision))
             )
             FROM page ORDER BY page.number",
            ready_predicate()
        ))?;
        let mut rows = query.query(params![project, page.after, page.through, ACTOR_ROUTE_PAGE])?;
        let mut count = 0;
        while let Some(row) = rows.next()? {
            count += 1;
            page.after = row.get(1)?;
            if row.get::<_, bool>(2)? {
                let issue = parse_id(&row.get::<_, String>(0)?)?;
                let work = Self::observe_destination(&tx, issue, &project)?;
                return Ok(match work {
                    Some(work) => ActorRouteTurn::Evaluate(project, Box::new(work)),
                    None => ActorRouteTurn::Continue,
                });
            }
        }
        if count < ACTOR_ROUTE_PAGE || page.after == page.through {
            *position = None;
        }
        Ok(ActorRouteTurn::Continue)
    }

    /// Existing waits must predate new work even if the wall clock moved
    /// backwards while the deployment was stopped.
    pub(crate) fn restored_pickup_clock<'a>(
        deployment: runner_backoff::Clock,
        stores: impl IntoIterator<Item = &'a Self>,
    ) -> Result<runner_backoff::Clock> {
        let mut floor = deployment.now();
        for store in stores {
            let last: i64 = store.db.query_row(
                "SELECT coalesce(max(pickup_since),0) FROM issues WHERE pickup_since>0",
                [],
                |row| row.get(0),
            )?;
            floor = floor.max(last.checked_add(1).ok_or(Error::InvalidActivity)?);
        }
        runner_backoff::Clock::anchored(floor)
    }

    pub(crate) fn set_deployment_pickup_clock(&mut self, clock: runner_backoff::Clock) {
        self.deployment_pickup_clock = Some(clock);
    }

    pub(crate) fn publish_destination(
        &mut self,
        project: &str,
        evaluated: Evaluated,
    ) -> Result<()> {
        let issue = evaluated.issue();
        // Pickup timestamps are compared across named instances. Use the common
        // deployment clock, not this store's independently recovered lease clock.
        let now = self
            .deployment_pickup_clock
            .map_or_else(|| self.runner_backoff_now(), runner_backoff::Clock::now);
        let tx = self.db.transaction()?;
        if project_archive::archived(&tx, project)? {
            return Ok(());
        }
        let agent = evaluated.is_agent();
        if let Published::Current(change) =
            agent_routes::publish(&tx, project, route_status(&tx, issue)?, evaluated)?
        {
            // During a policy or issue edit the cached route may be withdrawn.
            // Re-ranking an issue in the same state must not reset its wait.
            tx.execute(
                "UPDATE issues SET pickup_since=CASE WHEN ?2 THEN ?3 ELSE 0 END
                 WHERE id=?1 AND ((pickup_since=0) = ?2)",
                params![issue.to_string(), agent, now],
            )?;
            if let Some(change) = change {
                if let Some(before) = change.before {
                    route_event(&tx, issue, "route_exited", before)?;
                }
                if let Some(after) = change.after {
                    route_event(&tx, issue, "route_entered", after)?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn destination_policy(&self, key: &str) -> Result<Policy> {
        execution_access::require_owner(&self.db, &self.keys, key)?;
        Ok(self.db.query_row(
            "SELECT revision,coalesce(source,'') FROM routing_policy WHERE singleton=1",
            [],
            |row| {
                Ok(Policy {
                    revision: row.get(0)?,
                    source: row.get(1)?,
                })
            },
        )?)
    }

    pub(crate) fn install_destination(&mut self, key: &str, body: ReplacePolicy) -> Result<Policy> {
        let tx = self.db.transaction()?;
        execution_access::require_owner(&tx, &self.keys, key)?;
        let changed = tx.execute(
            "UPDATE routing_policy SET revision=revision+1,source=nullif(?,'')
             WHERE singleton=1 AND revision=?",
            params![body.source, body.base_revision],
        )?;
        if changed != 1 {
            return Err(Error::Conflict("stale policy revision"));
        }
        tx.commit()?;
        self.destination_policy(key)
    }

    pub(super) fn project_supports_pickup(&self, project: &str) -> bool {
        project == PROJECT
            || self
                .connections
                .values()
                .filter_map(RunnerConnection::declaration)
                .any(|d| {
                    d.profile_scopes()
                        .any(|scope| scope.project_id.as_deref().is_none_or(|id| id == project))
                        || d.enabled_agents().is_some_and(|scopes| {
                            scopes.iter().any(|scope| scope.project_id == project)
                        })
                })
    }

    pub(super) fn route_diagnostics(
        &self,
        tx: &Transaction<'_>,
        issue: Uuid,
        project: &str,
        workflow: &str,
        state: &str,
    ) -> Result<(RouteView, Option<&'static str>)> {
        if project_archive::archived(tx, project)? {
            return Ok((RouteView::Ineligible, Some("project_archived")));
        }
        let route = agent_routes::inspect(tx, issue, project, route_status(tx, issue)?)?;
        let pickup_hold = self.pickup_hold(tx, &route, issue, project, workflow, state)?;
        Ok((route, pickup_hold))
    }

    fn pickup_hold(
        &self,
        tx: &Transaction<'_>,
        route: &RouteView,
        issue: Uuid,
        project: &str,
        workflow: &str,
        state: &str,
    ) -> Result<Option<&'static str>> {
        let route_pairs = match route {
            RouteView::Routed {
                destination: Destination::Agent { pairs },
                ..
            } => Some(pairs.as_slice()),
            _ => None,
        };
        let agent = route_pairs.is_some();
        if agent
            || (project != PROJECT
                && matches!(route, RouteView::Held(Hold::Pending | Hold::MissingPolicy)))
        {
            if project_pause::paused(tx, project)? {
                return Ok(Some("project_pickup_paused"));
            }
            let allowed_route = route_pairs
                .map(|pairs| agent_settings::allowed_route_pairs(tx, project, state, pairs))
                .transpose()?;
            use agent_settings::RouteStateAllowance::*;
            let allowed_pairs = match &allowed_route {
                Some(Allowed(pairs)) => pairs.as_slice(),
                Some(Unconfigured) => return Ok(Some("agent_pairs_unconfigured")),
                Some(Disabled) => return Ok(Some("agent_pickup_disabled")),
                Some(NoneAllowed) => return Ok(Some("agent_pair_not_allowed")),
                None => &[],
            };
            let allowed_refs: Vec<_> = allowed_pairs
                .iter()
                .map(agent_settings::Pair::borrowed)
                .collect();
            let mut declared = Vec::new();
            let mut matching = 0;
            let mut unpaused = 0;
            let mut free_match = false;
            let now = self.scheduling_time();
            for (runner, connection) in self.connections.iter() {
                if !connection
                    .declaration()
                    .is_some_and(|d| permits_agent(d, project, workflow, state))
                {
                    continue;
                }
                let user = match execution_access::runner_consent_user(tx, *runner) {
                    Ok(user) => user,
                    Err(Error::Unauthorized) => continue,
                    Err(err) => return Err(err),
                };
                if !scheduling::has_consent(tx, issue, user.as_deref())? {
                    continue;
                }
                let pairs = available_pairs(connection, project, &[]);
                let runner_matches = if agent {
                    allowed_refs.iter().any(|pair| pairs.contains(pair))
                } else {
                    agent_settings::accepts_any(tx, project, state, &pairs)?
                };
                if runner_matches {
                    matching += 1;
                    if !runner_pickup::paused(tx, *runner)? {
                        unpaused += 1;
                        if !free_match && !runner_backoff::active(tx, *runner, now.backoff)? {
                            let reservations = dispatch::Reservation::read(tx, *runner)?;
                            let charges: Vec<_> = reservations
                                .iter()
                                .map(dispatch::Reservation::charge)
                                .collect();
                            let free = available_pairs(connection, project, &charges);
                            free_match =
                                !agent || allowed_refs.iter().any(|pair| free.contains(pair));
                        }
                    }
                }
                declared.extend(pairs);
            }
            let all_paused = if agent && self.connections.is_empty() {
                tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM runners) AND NOT EXISTS(SELECT 1 FROM runners WHERE paused=0)",
                    [],
                    |row| row.get::<_, bool>(0),
                )?
            } else {
                matching > 0 && unpaused == 0
            };
            if agent && all_paused && !allowed_refs.is_empty() {
                return Ok(Some("runner_pickup_paused"));
            }
            if !agent && project != PROJECT && declared.is_empty() {
                return Ok(Some("runner_unavailable"));
            }
            if agent {
                if !free_match
                    && !scheduling::covers_issue(
                        tx,
                        (project, workflow, state),
                        issue,
                        &allowed_refs,
                        &self.connections,
                        now,
                    )?
                {
                    return Ok(Some("agent_pair_unavailable"));
                }
                return self.repository_hold(tx, project, state);
            }
        }
        Ok(None)
    }

    #[cfg(test)]
    pub(crate) fn availability(&self, generation: Uuid) -> Result<Option<Availability>> {
        self.availability_for(parse_id(RUNNER_ID)?, generation)
    }

    pub(crate) fn availability_for(
        &self,
        runner: Uuid,
        generation: Uuid,
    ) -> Result<Option<Availability>> {
        Ok(self
            .ranked_availability_for(runner, generation)?
            .map(|offer| offer.available))
    }

    fn scheduling_time(&self) -> scheduling::Now {
        scheduling::Now {
            work: (self.clock)(),
            backoff: self.runner_backoff_now(),
        }
    }

    pub(crate) fn ranked_availability_for(
        &self,
        runner: Uuid,
        generation: Uuid,
    ) -> Result<Option<RankedOffer>> {
        let Some(connection) = self
            .connections
            .get(&runner)
            .filter(|_| self.active_runner_generation(runner, generation))
        else {
            return Ok(None);
        };
        let tx = self.db.unchecked_transaction()?;
        if restore::identity(&tx)?.is_some()
            || runner_pickup::paused(&tx, runner)?
            || runner_backoff::active(&tx, runner, self.runner_backoff_now())?
        {
            return Ok(None);
        }
        let reservations = dispatch::Reservation::read(&tx, runner)?;
        let charges: Vec<_> = reservations
            .iter()
            .map(dispatch::Reservation::charge)
            .collect();
        if !connection.has_available_capacity(&charges) {
            return Ok(None);
        }
        scheduling::best(
            &tx,
            runner,
            generation,
            connection,
            &self.connections,
            &charges,
            self.scheduling_time(),
        )
    }

    pub(crate) fn register_available(&mut self, key: &str, body: Register) -> Result<Assignment> {
        self.register_ranked_available(key, body, GlobalRanking::Local)
    }

    pub(crate) fn register_ranked_available(
        &mut self,
        key: &str,
        body: Register,
        expected: GlobalRanking,
    ) -> Result<Assignment> {
        let runner = self.runner(key)?;
        let Availability {
            instance_id: _,
            generation,
            project_id,
            workflow,
            state,
        } = body.available;
        let connection = self
            .connections
            .get(&runner)
            .filter(|_| self.active_runner_generation(runner, generation))
            .cloned()
            .ok_or(Error::CapabilityUnavailable)?;

        let connections = self.connections.clone();
        let now = self.scheduling_time();
        self.reserve_agent(
            key,
            body.request,
            (&project_id, &workflow, &state),
            |tx, runner| {
                let project = &project_id;
                if !connection
                    .declaration()
                    .is_some_and(|d| permits_agent(d, project, &workflow, &state))
                {
                    return Err(Error::Conflict("work is no longer available"));
                }
                let reservations = dispatch::Reservation::read(tx, runner)?;
                let charges: Vec<_> = reservations
                    .iter()
                    .map(dispatch::Reservation::charge)
                    .collect();
                let mut profiles: Vec<_> = connection
                    .available_for_project(project, &charges)
                    .collect();
                profiles.sort_unstable_by_key(|capability| (capability.pair, capability.profile));
                let state_allowed = agent_settings::allowed_pairs(tx, project, &state)?;
                let all_declared_pairs = available_pairs(&connection, project, &[]);
                let free_pairs = available_pairs(&connection, project, &charges);
                if !state_allowed
                    .iter()
                    .any(|pair| all_declared_pairs.contains(&pair.borrowed()))
                {
                    return Err(Error::OfferPairWithdrawn);
                }
                let allowed_free: Vec<_> = free_pairs
                    .into_iter()
                    .filter(|pair| {
                        state_allowed
                            .iter()
                            .any(|allowed| allowed.borrowed() == *pair)
                    })
                    .collect();
                if allowed_free.is_empty() {
                    return Err(Error::Conflict("runner slot is occupied"));
                }
                if !agents::repository_selection_valid(
                    tx,
                    project,
                    &state,
                    activity::high_water(tx)?,
                )? {
                    return Err(Error::Conflict(agents::INVALID_REPOSITORY_DECLARATION));
                }
                project_pause::allow_pickup(tx, project)?;
                let winner = scheduling::best(
                    tx,
                    runner,
                    generation,
                    &connection,
                    &connections,
                    &charges,
                    now,
                )?
                .ok_or(Error::Conflict("work is no longer available"))?;
                // A fresh request must still match the global observation, even if
                // local work appeared after an empty global scan.
                match &expected {
                    GlobalRanking::Local => (),
                    GlobalRanking::Winner(rank) if *rank == winner.rank => (),
                    _ => return Err(Error::Conflict("work is no longer available")),
                }
                if winner.available.project_id != *project {
                    return Err(Error::OfferProjectChanged);
                }
                if winner.available.workflow != workflow || winner.available.state != state {
                    return Err(Error::Conflict("work is no longer available"));
                }
                let route_pairs = agent_routes::decode_pairs(&winner.pairs)
                    .map_err(|_| Error::InvalidActivity)?;
                let mut selection = None;
                for choice in &route_pairs {
                    let wanted = ModelEffort {
                        model: &choice.model,
                        effort: &choice.effort,
                    };
                    if !state_allowed
                        .iter()
                        .any(|allowed| allowed.borrowed() == wanted)
                    {
                        continue;
                    }
                    if let Some(capability) =
                        profiles.iter().find(|capability| capability.pair == wanted)
                    {
                        selection = Some((capability.pair, capability.profile, capability.harness));
                        break;
                    }
                }
                selection.ok_or(Error::Conflict("work is no longer available"))
            },
        )
    }

    pub(crate) fn finish_registered_admission(
        &mut self,
        plan: agents::AdmissionPlan,
        key: &str,
        repositories: Result<Vec<agents::FrozenRepository>>,
    ) -> Result<()> {
        let connections = self.connections.clone();
        let id = plan.run.to_string();
        self.finish_agent_admission(plan, key, repositories, |tx| {
            let (project, workflow, state): (String, String, String) = registered_scope(tx, &id)?;
            project_pause::allow_pickup(tx, &project)?;
            let runner = runner_registry::run_runner(tx, &id)?;
            let connection = connections
                .get(&runner)
                .ok_or(Error::CapabilityUnavailable)?;
            if !pair_allowed(tx, &id, &project, &state, Some(connection))?
                || !dispatch::pending_can_start(tx, connection, runner, &id)?
            {
                return Err(Error::CapabilityUnavailable);
            }
            if !connection
                .declaration()
                .is_some_and(|d| permits_agent(d, &project, &workflow, &state))
                || !has_eligible_work_for_run(tx, &id, &project, &workflow, &state, runner)?
            {
                return Err(Error::CapabilityUnavailable);
            }
            Ok(())
        })?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn admit_registered(&mut self, id: Uuid, key: &str, execution: Uuid) -> Result<()> {
        if let agents::Admission::Pending(plan) =
            self.plan_registered_admission(id, key, execution)?
        {
            let repository = plan.resolve_repositories();
            self.finish_registered_admission(*plan, key, repository)?;
        }
        Ok(())
    }

    pub(crate) fn agent_candidates(
        &mut self,
        key: &str,
        run: Uuid,
        execution: Uuid,
    ) -> Result<Vec<Candidate>> {
        let connections = self.connections.clone();
        self.with_agent_launch(run, key, execution, |tx, _, _| {
            let (project, workflow, state): (String, String, String) =
                registered_scope(tx, &run.to_string())?;
            let runner = runner_registry::run_runner(tx, &run.to_string())?;
            let connection = connections.get(&runner);
            if project_pause::paused(tx, &project)?
                || runner_pickup::paused(tx, runner)?
                || !pair_allowed(tx, &run.to_string(), &project, &state, connection)?
            {
                return Ok(Vec::new());
            }
            let declaration = connection.and_then(RunnerConnection::declaration);
            // The deployment removes an instance projection when the runner
            // withdraws its last scope there. Without a projection, none of
            // these candidates could be claimed.
            if (declaration.is_none() && crate::deployment::attached(tx)?)
                || declaration.is_some_and(|d| !permits_agent(d, &project, &workflow, &state))
            {
                return Ok(Vec::new());
            }
            let (model, effort, _, _) = Store::registered_capability(tx, &run.to_string())?;
            let pair = ModelEffort {
                model: &model,
                effort: &effort,
            };
            candidates_for_pair(
                tx,
                &project,
                Some(&workflow),
                Some(&state),
                execution_access::runner_consent_user(tx, runner)?.as_deref(),
                Some(pair),
                32,
            )
        })
    }

    pub(crate) fn take_published_claim(
        &mut self,
        key: &str,
        run: Uuid,
        body: Claim,
    ) -> Result<Uuid> {
        let connections = self.connections.clone();
        let c = body.candidate;
        self.claim_issue(
            run,
            key,
            body.execution_id,
            agents::ClaimRequest {
                request: body.request,
                issue: c.issue,
                version: c.version,
            },
            |tx, stamp| {
                project_pause::allow_pickup(tx, stamp.project)?;
                let runner = runner_registry::run_runner(tx, &run.to_string())?;
                let connection = connections.get(&runner).ok_or(Error::CapabilityUnavailable)?;
                if !pair_allowed(tx, &run.to_string(), stamp.project, stamp.state, Some(connection))?
                    || !connection.declaration().is_some_and(|d| permits_agent(d, stamp.project, stamp.workflow, stamp.state)) {
                    return Err(Error::CapabilityUnavailable);
                }
                let work: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM workflow_states WHERE revision=? AND id=? AND kind='active')",
                    params![stamp.workflow_revision,stamp.state], |row| row.get(0),
                )?;
                if !work { return Err(Error::Conflict("state is unavailable for agent pickup")); }
                let RouteView::Routed { decision, destination: Destination::Agent { pairs } } =
                    agent_routes::inspect(
                        tx,
                        stamp.request.issue,
                        stamp.project,
                        route_status(tx, stamp.request.issue)?,
                    )?
                else {
                    return Err(Error::Conflict("issue is not currently routed to an agent"));
                };
                let (model, effort, _, _) = Store::registered_capability(tx, &run.to_string())?;
                if !pairs.iter().any(|pair| pair.model == model && pair.effort == effort) {
                    return Err(Error::Conflict(
                        "issue is not currently routed to this run's model and effort",
                    ));
                }
                Ok(Some(decision))
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allow_fixed_fixture(store: &mut Store, project: &str, states: &[&str]) -> Result<()> {
        for state in states {
            store.set_agent_pairs(
                "test-user",
                project,
                parse_id(state)?,
                agent_settings::SetPairs {
                    base_revision: 0,
                    pairs: vec![agent_settings::Pair {
                        model: FIXED_CHOICE.model.into(),
                        effort: FIXED_CHOICE.effort.into(),
                    }],
                },
            )?;
        }
        Ok(())
    }

    #[test]
    fn issue_show_reports_current_destination_without_resolving_or_reserving_work()
    -> anyhow::Result<()> {
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let issue = Uuid::new_v4();
        store.db.execute(
            "INSERT INTO issues(number,id,task,workflow_state) VALUES (1,?,'route diagnostics',?)",
            params![issue.to_string(), WorkflowStateId::IMPLEMENT.as_str()],
        )?;
        store
            .db
            .execute("UPDATE routing_policy SET source=NULL", [])?;
        let show = |store: &Store| -> Result<Value> {
            let changes = store.db.total_changes();
            let reply = store.show_project_issue("test-user", PROJECT, "1")?;
            assert_eq!(store.db.total_changes(), changes, "show must not write");
            assert_eq!(reply["issue_id"], issue.to_string());
            Ok(reply)
        };

        let missing_policy = show(&store)?;
        assert_eq!(missing_policy["effective_status"], "ready");
        assert_eq!(
            missing_policy["route"],
            json!({"kind":"held","reason":"missing_policy"})
        );
        assert!(missing_policy["pickup_hold_reason"].is_null());
        assert_eq!(missing_policy["hold_reason"], "missing_policy");

        for (index, destination) in [
            json!({"kind":"agent","pairs":[FIXED_CHOICE]}),
            json!({"kind":"external_actor","actor":"ci"}),
            json!({"kind":"user","user_id":"alice"}),
            json!({"kind":"any_user"}),
            json!({"kind":"any_actor"}),
            json!({"kind":"held","reason":"undefined"}),
        ]
        .into_iter()
        .enumerate()
        {
            let source = if destination["kind"] == "held" {
                format!(
                    "package shunt.routing\ndestination := {{\"kind\":\"agent\",\"pairs\":[{}]}} if input.issue.task == \"other\"",
                    serde_json::to_string(&FIXED_CHOICE)?
                )
            } else {
                format!("package shunt.routing\ndestination := {destination}")
            };
            store.install_destination(
                "test-user",
                ReplacePolicy {
                    base_revision: index as i64 + 1,
                    source,
                },
            )?;
            let pending = show(&store)?;
            assert_eq!(pending["effective_status"], "ready");
            assert_eq!(pending["route"], json!({"kind":"held","reason":"pending"}));
            assert_eq!(pending["hold_reason"], "route_pending");
            let work = store
                .next_destination(PROJECT)?
                .expect("show must not publish a route");
            store.publish_destination(PROJECT, work.evaluate().unwrap())?;
            let routed = show(&store)?;
            assert_eq!(routed["effective_status"], "ready");
            assert_eq!(routed["route"], destination);
            if destination["kind"] == "agent" {
                assert_eq!(routed["pickup_hold_reason"], "agent_pair_unavailable");
            } else {
                assert!(routed["pickup_hold_reason"].is_null());
            }

            if destination["kind"] == "agent" {
                store.set_project_pickup(
                    "test-user",
                    Some(PROJECT),
                    crate::project_pause::SetPickup {
                        base_revision: 1,
                        paused: true,
                    },
                )?;
                let paused = show(&store)?;
                assert_eq!(paused["effective_status"], "ready");
                assert_eq!(paused["route"], destination);
                assert_eq!(paused["pickup_hold_reason"], "project_pickup_paused");
                assert_eq!(paused["hold_reason"], "project_pickup_paused");
                store.set_project_pickup(
                    "test-user",
                    Some(PROJECT),
                    crate::project_pause::SetPickup {
                        base_revision: 2,
                        paused: false,
                    },
                )?;
            }
        }

        store.db.execute(
            "UPDATE restore_control SET restore_id=?",
            [Uuid::new_v4().to_string()],
        )?;
        let held_restore = show(&store)?;
        assert_eq!(held_restore["effective_status"], "ready");
        assert_eq!(
            held_restore["route"],
            json!({"kind":"held","reason":"undefined"})
        );
        assert_eq!(held_restore["pickup_hold_reason"], "restore_hold");
        assert_eq!(held_restore["hold_reason"], "route_undefined");

        // An ineligible issue never publishes a destination from a retained policy row.
        store.db.execute(
            "UPDATE issues SET manually_parked=1 WHERE id=?",
            [issue.to_string()],
        )?;
        let parked = show(&store)?;
        assert_eq!(parked["effective_status"], "parked");
        assert_eq!(parked["route"], json!({"kind":"ineligible"}));
        Ok(())
    }

    #[test]
    fn issue_show_does_not_apply_the_viewers_stop_hold_to_other_work() -> anyhow::Result<()> {
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let earlier = recovery_tests::issue(&mut store);
        let attempt = recovery_tests::claim(&mut store);
        let execution = Uuid::new_v4();
        store.start(
            attempt.run_id,
            &attempt.run_key,
            Start {
                execution_id: execution,
            },
        )?;
        store.finish(
            attempt.run_id,
            &attempt.run_key,
            execution,
            Finish {
                process: ProcessResult::Exited {
                    code: 0,
                    checkouts: vec![],
                },
                usage: None,
            },
        )?;
        assert_eq!(
            store.show("test-user", earlier)?["run"]["stop_pending"],
            true
        );
        let current = recovery_tests::issue(&mut store);

        let alternate_member = format!("sk-shu-{}", "ab".repeat(32));
        let fingerprint = hex::encode(execution_access::fingerprint(&alternate_member).unwrap());
        store.grant_member("test-user", "member".into(), &fingerprint)?;
        let alternate_key = format!("sk-shn-{}", "cd".repeat(32));
        let alternate = store.register_runner(
            &alternate_member,
            crate::runner_registration::Register {
                name: "alternate runner".into(),
                bearer: alternate_key.clone(),
            },
        )?;
        let generation = store.declare(&alternate_key, None, Declaration::local_command())?;
        let consent = store.issue_consent(&alternate_member, Some(PROJECT), current)?;
        assert!(
            store
                .set_issue_consent(
                    &alternate_member,
                    Some(PROJECT),
                    current,
                    crate::issue_consent::SetConsent {
                        base_version: consent.version,
                        allowed: true
                    },
                )?
                .allowed
        );

        for (index, destination) in [
            json!({"kind":"external_actor","actor":"ci"}),
            json!({"kind":"any_user"}),
            json!({"kind":"agent","pairs":[FIXED_CHOICE]}),
        ]
        .into_iter()
        .enumerate()
        {
            store.install_destination(
                "test-user",
                ReplacePolicy {
                    base_revision: index as i64 + 1,
                    source: format!("package shunt.routing\ndestination := {destination}"),
                },
            )?;
            let work = {
                let tx = store.db.unchecked_transaction()?;
                Store::observe_destination(&tx, current, PROJECT)?.unwrap()
            };
            store.publish_destination(PROJECT, work.evaluate().unwrap())?;
            let view = store.show("test-user", current)?;
            assert_eq!(view["effective_status"], "ready");
            assert_eq!(view["route"], destination);
            assert_eq!(view["pickup_hold_reason"], Value::Null);
            assert_eq!(
                view["hold_reason"],
                format!("awaiting verified local stop for run {}", attempt.run_id)
            );
        }
        let available = store
            .availability_for(alternate.id, generation)?
            .expect("the alternate runner can pick up the agent-routed issue");
        assert_eq!(available.project_id, PROJECT);
        Ok(())
    }

    #[test]
    fn opted_out_prefix_does_not_expand_pickup_seek_work() -> anyhow::Result<()> {
        use rusqlite::StatementStatus::{Sort, VmStep};

        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let state = WorkflowStateId::IMPLEMENT.as_str();
        let workflow = definitions::STARTER_WORKFLOW.to_string();
        // The configured starter fixture already allows its Implement pair.
        let generation = store.declare("test-runner", None, Declaration::local_command())?;
        store.db.execute(
            "INSERT INTO issues(number,id,task,workflow_state) VALUES
             (99999,'00000000-0000-0000-0000-999999999999','eligible',?1)",
            [state],
        )?;

        let mut measurements = Vec::new();
        for (from, through) in [(1, 32), (33, 8192)] {
            store.db.execute(
                "WITH RECURSIVE numbers(n) AS (VALUES(?1) UNION ALL SELECT n+1 FROM numbers WHERE n<?2)
                 INSERT INTO issues(number,id,task,workflow_state,manually_parked)
                 SELECT n,printf('00000000-0000-0000-0000-%012d',n),'opted out',?3,1 FROM numbers",
                params![from, through, state],
            )?;
            store.db.execute(
                "INSERT OR IGNORE INTO agent_routes(
                     issue_id,issue_version,state_entry_version,project_id,workflow_id,state_id,
                     workflow_revision,policy_revision,decision_id,outcome,pairs
                 )
                 SELECT i.id,i.version,i.state_entry_version,i.project_id,i.workflow_id,i.workflow_state,
                        h.revision,p.revision,i.id,'agent','[{\"model\":\"local-command\",\"effort\":\"fixed\"}]'
                 FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id CROSS JOIN routing_policy p
                 WHERE i.number>=?1",
                [from],
            )?;
            assert_eq!(store.availability(generation)?.unwrap().state, state);
            let stmt = store
                .db
                .prepare_cached(&scheduling::candidate_query(false))?;
            let steps = stmt.reset_status(VmStep);
            assert_eq!(stmt.reset_status(Sort), 0);
            drop(stmt);
            let tx = store.db.unchecked_transaction()?;
            let queue = candidates(&tx, PROJECT, Some(&workflow), Some(state), None)?;
            assert_eq!(queue.len(), 1);
            assert_eq!(queue[0].number, 99999);
            measurements.push(steps);
        }
        assert_eq!(measurements[0], measurements[1]);
        assert!(measurements[1] < 5000, "{measurements:?}");
        Ok(())
    }

    #[test]
    fn omitted_declaration_seeks_past_withdrawn_state_backlog() -> anyhow::Result<()> {
        use rusqlite::StatementStatus::{Run, Sort, VmStep};

        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let workflow = definitions::STARTER_WORKFLOW.to_string();
        let withdrawn = WorkflowStateId::IMPLEMENT.as_str();
        let allowed = Uuid::from_u128(71).to_string();
        store.db.execute(
            "INSERT INTO workflow_states(revision,id,kind,name,position)
             SELECT revision,?1,'active','Allowed',2 FROM workflow_heads WHERE id=?2",
            params![allowed, workflow],
        )?;
        store.set_agent_pairs(
            "test-user",
            PROJECT,
            parse_id(withdrawn)?,
            agent_settings::SetPairs {
                base_revision: 1,
                pairs: vec![],
            },
        )?;
        allow_fixed_fixture(&mut store, PROJECT, &[&allowed])?;
        let generation = store.declare("test-runner", None, Declaration::local_command())?;
        let sql = scheduling::candidate_query(false);
        let plan = store
            .db
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?
            .query_map(
                params![
                    PROJECT,
                    workflow,
                    allowed,
                    serde_json::to_string(&[FIXED_CHOICE])?,
                    "[]",
                    false
                ],
                |row| row.get::<_, String>(3),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert!(
            plan.iter()
                .any(|step| step.contains("SEARCH i USING INDEX launch_candidates_by_wait")),
            "{plan:?}"
        );
        let mut measurements = Vec::new();
        for (from, through) in [(1, 32), (33, 65_536)] {
            store.db.execute(
                "WITH RECURSIVE numbers(n) AS (VALUES(?1) UNION ALL SELECT n+1 FROM numbers WHERE n<?2)
                 INSERT INTO issues(number,id,task,workflow_state)
                 SELECT n,printf('00000000-0000-0000-0000-%012d',n),'withdrawn',?3 FROM numbers",
                params![from, through, withdrawn],
            )?;
            store.db.execute(
                "INSERT INTO issues(number,id,task,workflow_state)
                 VALUES(?1,'00000000-0000-0000-0000-999999999999','later eligible work',?2)
                 ON CONFLICT(id) DO UPDATE SET number=excluded.number",
                params![through + 1, allowed],
            )?;
            store.db.execute(
                "INSERT OR IGNORE INTO agent_routes(
                     issue_id,issue_version,state_entry_version,project_id,workflow_id,state_id,
                     workflow_revision,policy_revision,decision_id,outcome,pairs
                 )
                 SELECT i.id,i.version,i.state_entry_version,i.project_id,i.workflow_id,i.workflow_state,
                        h.revision,p.revision,i.id,'agent','[{\"model\":\"local-command\",\"effort\":\"fixed\"}]'
                 FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id CROSS JOIN routing_policy p
                 WHERE i.number>=?1",
                 [from],
            )?;
            let start = std::time::Instant::now();
            assert_eq!(store.availability(generation)?.unwrap().state, allowed);
            let elapsed = start.elapsed();
            let stmt = store.db.prepare_cached(&sql)?;
            assert_eq!(stmt.reset_status(Run), 1);
            assert_eq!(stmt.reset_status(Sort), 0);
            let steps = stmt.reset_status(VmStep);
            measurements.push(steps);
            eprintln!(
                "omitted declaration, {through} withdrawn issues: {steps} VM steps, {elapsed:?} end to end"
            );
            // Leave room for the next batch of withdrawn issues.
            store.db.execute(
                "UPDATE issues SET number=100000 WHERE workflow_state=?",
                [&allowed],
            )?;
        }
        assert!(measurements[1] < 5_000, "VM steps: {measurements:?}");
        assert_eq!(measurements[0], measurements[1]);
        Ok(())
    }

    #[test]
    fn personal_pickup_seeks_only_the_runners_consent_within_a_state() -> anyhow::Result<()> {
        use rusqlite::StatementStatus::{Sort, VmStep};
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let workflow = definitions::STARTER_WORKFLOW.to_string();
        let new_state = Uuid::from_u128(71).to_string();
        let state = new_state.as_str();
        store.db.execute(
            "INSERT INTO workflow_states(revision,id,kind,name,position)
             SELECT revision,?1,'active','Personal pickup',2 FROM workflow_heads WHERE id=?2",
            params![state, workflow],
        )?;
        allow_fixed_fixture(&mut store, PROJECT, &[state])?;
        let member_key = format!("sk-shu-{}", "bc".repeat(32));
        let fingerprint = hex::encode(execution_access::fingerprint(&member_key).unwrap());
        store.grant_member("test-user", "member".into(), &fingerprint)?;
        store.db.execute_batch(
            "WITH RECURSIVE n(num) AS (VALUES(1) UNION ALL SELECT num+1 FROM n WHERE num<10001)
             INSERT INTO issues(number,id,task) SELECT num,printf('00000000-0000-0000-0000-%012d',num),'fixture' FROM n;"
        )?;
        store
            .db
            .execute("UPDATE issues SET workflow_state=?", [state])?;
        store.db.execute_batch(
            "INSERT INTO agent_routes(issue_id,issue_version,state_entry_version,project_id,workflow_id,state_id,
                workflow_revision,policy_revision,decision_id,outcome,pairs)
             SELECT i.id,i.version,i.state_entry_version,i.project_id,i.workflow_id,i.workflow_state,
                h.revision,p.revision,i.id,'agent','[{\"model\":\"local-command\",\"effort\":\"fixed\"}]'
             FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id CROSS JOIN routing_policy p;
             INSERT INTO issue_runner_opt_ins(issue_id,user_id,project_id,workflow_id,state_id,issue_number)
             SELECT id,CASE number WHEN 1 THEN 'user' ELSE 'member' END,project_id,workflow_id,workflow_state,number
             FROM issues WHERE number IN (1,10001);"
        )?;
        let sql = scheduling::candidate_query(true);
        let mut stmt = store.db.prepare_cached(&sql)?;
        let id: String = stmt.query_row(
            params![
                PROJECT,
                workflow,
                state,
                serde_json::to_string(&[FIXED_CHOICE])?,
                "[]",
                false,
                "member"
            ],
            |r| r.get(1),
        )?;
        assert_eq!(id, Uuid::from_u128(0x10001).to_string());
        assert!(stmt.get_status(VmStep) < 1_500);
        assert_eq!(stmt.get_status(Sort), 0);
        drop(stmt);
        let tx = store.db.transaction()?;
        assert_eq!(
            candidates(&tx, PROJECT, Some(&workflow), Some(state), Some("member"))?[0].number,
            10001
        );
        assert_eq!(
            candidates(&tx, PROJECT, Some(&workflow), Some(state), Some("user"))?[0].number,
            1
        );
        assert!(candidates(&tx, PROJECT, Some(&workflow), Some(state), Some("nobody"))?.is_empty());
        Ok(())
    }

    #[test]
    fn availability_bounds_dense_sparse_and_sibling_backlogs() -> anyhow::Result<()> {
        use rusqlite::StatementStatus::{Run, VmStep};
        use shunt::runner_declaration::Declaration;

        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let enabled = Uuid::from_u128(71);
        let later = Uuid::from_u128(72);
        let workflow = definitions::STARTER_WORKFLOW.to_string();
        for (state, name, position) in [(enabled, "Enabled", 2), (later, "Later", 3)] {
            store.db.execute(
                "INSERT INTO workflow_states(revision,id,kind,name,position)
                 SELECT revision,?1,'active',?2,?3 FROM workflow_heads WHERE id=?4",
                params![state.to_string(), name, position, workflow],
            )?;
        }
        allow_fixed_fixture(
            &mut store,
            PROJECT,
            &[&enabled.to_string(), &later.to_string()],
        )?;
        store.db.execute(
            "WITH RECURSIVE numbers(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM numbers WHERE n<65538)
             INSERT INTO issues(number,id,task,workflow_state)
             SELECT n,printf('00000000-0000-0000-0000-%012d',n),'fixture',
                     CASE n WHEN 65537 THEN ?1 WHEN 65538 THEN ?2 ELSE ?3 END FROM numbers",
            params![enabled.to_string(), later.to_string(), WorkflowStateId::IMPLEMENT.as_str()],
        )?;
        store.db.execute_batch(
            "INSERT INTO agent_routes(
                 issue_id,issue_version,state_entry_version,project_id,workflow_id,state_id,
                 workflow_revision,policy_revision,decision_id,outcome,pairs
             )
             SELECT i.id,i.version,i.state_entry_version,i.project_id,i.workflow_id,i.workflow_state,
                    h.revision,p.revision,i.id,'agent','[{\"model\":\"local-command\",\"effort\":\"fixed\"}]'
             FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id CROSS JOIN routing_policy p;",
        )?;
        let sql = scheduling::candidate_query(false);
        let budget = |store: &Store, limit: i32, min_runs: i32| -> anyhow::Result<()> {
            let stmt = store.db.prepare_cached(&sql)?;
            let runs = stmt.reset_status(Run);
            let steps = stmt.reset_status(VmStep);
            assert!(
                runs >= min_runs && steps < limit,
                "runs={runs}, steps={steps}, limit={limit}"
            );
            assert_eq!(stmt.reset_status(rusqlite::StatementStatus::Sort), 0);
            Ok(())
        };
        let declare = |store: &mut Store, states: &[&str]| {
            let scopes = states
                .iter()
                .map(|state| format!("default/{workflow}/{state}").parse().unwrap())
                .collect();
            store.declare(
                "test-runner",
                None,
                Declaration::local_command().with_enabled_agents(Some(scopes)),
            )
        };

        let generation = declare(&mut store, &[&later.to_string(), &enabled.to_string()])?;
        let offer = store
            .availability(generation)?
            .expect("enabled state in the tail");
        assert_eq!(offer.state, enabled.to_string());
        budget(&store, 5_000, 2)?;

        let implement = WorkflowStateId::IMPLEMENT.as_str();
        let generation = declare(&mut store, &[implement])?;
        assert_eq!(store.availability(generation)?.unwrap().state, implement);
        budget(&store, 5_000, 1)?;

        // Force a prefix miss without changing the dense, eligible tail.
        store.db.execute(
            "UPDATE issues SET strikes=? WHERE number<=32",
            [STALL_LIMIT.get()],
        )?;
        assert_eq!(store.availability(generation)?.unwrap().state, implement);
        budget(&store, 5_000, 1)?;
        store
            .db
            .execute("UPDATE issues SET strikes=0 WHERE number<=32", [])?;

        let generation = declare(&mut store, &[])?;
        assert!(store.availability(generation)?.is_none());
        budget(&store, 1, 0)?;
        let omitted = Declaration::local_command().with_enabled_agents(None);
        let generation = store.declare("test-runner", None, omitted)?;
        assert_eq!(store.availability(generation)?.unwrap().state, implement);

        store.db.execute_batch(
            "INSERT INTO projects(id,name,default_workflow_id)
             SELECT 'sibling','Sibling',default_workflow_id FROM projects WHERE id='default';
             UPDATE issues SET project_id='sibling' WHERE number>33;
             UPDATE agent_routes SET project_id='sibling'
             WHERE issue_id IN (SELECT id FROM issues WHERE project_id='sibling');",
        )?;
        store.db.execute(
            "UPDATE issues SET strikes=? WHERE project_id='default' AND number<=32",
            [STALL_LIMIT.get()],
        )?;
        let generation = declare(&mut store, &[implement])?;
        assert_eq!(store.availability(generation)?.unwrap().state, implement);
        budget(&store, 5_000, 1)?;

        store.db.execute(
            "UPDATE issues SET strikes=? WHERE project_id='default' AND number=33",
            [STALL_LIMIT.get()],
        )?;
        assert!(store.availability(generation)?.is_none());
        budget(&store, 5_000, 1)?;

        store.db.execute_batch(
            "UPDATE issues SET project_id='sibling' WHERE project_id='default' AND number>1;
             UPDATE agent_routes SET project_id='sibling'
             WHERE issue_id IN (SELECT id FROM issues WHERE project_id='sibling' AND number<=33);
             UPDATE issues SET strikes=0 WHERE project_id='default';",
        )?;
        let generation = declare(&mut store, &[implement])?;
        assert_eq!(store.availability(generation)?.unwrap().state, implement);
        budget(&store, 1_000, 1)?;

        store.db.execute(
            "UPDATE issues SET strikes=? WHERE project_id='default'",
            [STALL_LIMIT.get()],
        )?;
        assert!(store.availability(generation)?.is_none());
        budget(&store, 1_000, 1)?;
        Ok(())
    }

    #[test]
    fn sibling_offers_allow_no_repository_and_skip_invalid_declarations() -> anyhow::Result<()> {
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let workflow = definitions::STARTER_WORKFLOW.to_string();
        let first_state = WorkflowStateId::IMPLEMENT.as_str();
        let later_state = Uuid::from_u128(73);
        store.db.execute(
            "INSERT INTO projects(id,name,default_workflow_id) VALUES('ops','Ops',?)",
            [&workflow],
        )?;
        store.db.execute(
            "INSERT INTO workflow_states(revision,id,kind,name,position)
             SELECT revision,?,'active','Second state',2 FROM workflow_heads WHERE id=?",
            params![later_state.to_string(), workflow],
        )?;
        store.db.execute(
            "INSERT INTO issues(project_id,number,id,task,workflow_state)
             VALUES('ops',1,?1,'invalid tuple',?2),('ops',2,?3,'eligible tuple',?4)",
            params![
                Uuid::from_u128(1).to_string(),
                first_state,
                Uuid::from_u128(2).to_string(),
                later_state.to_string()
            ],
        )?;
        allow_fixed_fixture(&mut store, "ops", &[first_state, &later_state.to_string()])?;
        let mut repo = recovery_tests::repository_fixture_item(
            "ops",
            Path::new("/synthetic-repository"),
            Some("main"),
        );
        repo.scope = shunt::context::ContextScope::ProjectState {
            project_id: "ops".into(),
            state_id: later_state,
        };
        store.owner_context_put("test-user", Some("ops"), repo)?;
        store.install_destination(
            "test-user",
            ReplacePolicy {
                base_revision: 1,
                source: "package shunt.routing\ndestination := {\"kind\":\"agent\",\"pairs\":[{\"model\":\"local-command\",\"effort\":\"fixed\"}]}".into(),
            },
        )?;
        while let Some(work) = store.next_destination("ops")? {
            store.publish_destination("ops", work.evaluate().unwrap())?;
        }
        let declaration = Declaration::local_command().with_enabled_agents(Some(vec![
            format!("ops/{workflow}/{first_state}").parse().unwrap(),
            format!("ops/{workflow}/{later_state}").parse().unwrap(),
        ]));
        let generation = store.declare("test-runner", None, declaration)?;
        let offer = store.availability(generation)?.unwrap();
        assert_eq!(offer.state, first_state);

        let mut invalid = recovery_tests::repository_fixture_item(
            "ops",
            Path::new("/synthetic-repository"),
            None,
        );
        invalid.scope = shunt::context::ContextScope::ProjectState {
            project_id: "ops".into(),
            state_id: Uuid::parse_str(first_state)?,
        };
        store.owner_context_put("test-user", Some("ops"), invalid)?;
        assert_eq!(
            store.availability(generation)?.unwrap().state,
            later_state.to_string()
        );
        Ok(())
    }

    #[test]
    fn runner_pause_fences_an_admission_planned_before_the_pause() -> anyhow::Result<()> {
        const USER: &str = "test-user";
        const RUNNER: &str = "test-runner";
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        recovery_tests::issue(&mut store);
        store.install_destination(
            USER,
            ReplacePolicy {
                base_revision: 1,
                source: "package shunt.routing\ndestination := {\"kind\":\"agent\",\"pairs\":[{\"model\":\"local-command\",\"effort\":\"fixed\"}]}".into(),
            },
        )?;
        let work = store.next_destination(PROJECT)?.unwrap();
        store.publish_destination(PROJECT, work.evaluate().unwrap())?;
        let generation = store.declare(RUNNER, None, Declaration::local_command())?;
        let assignment = store.register_available(
            RUNNER,
            Register {
                request: Uuid::new_v4(),
                available: store.availability(generation)?.unwrap(),
            },
        )?;
        let execution = Uuid::new_v4();
        let plan = |store: &mut Store| {
            store.plan_registered_admission(assignment.run_id, &assignment.run_key, execution)
        };
        let agents::Admission::Pending(before_pause) = plan(&mut store)? else {
            anyhow::bail!("expected pending admission");
        };
        let set_pickup = |store: &mut Store, paused, base_revision| {
            store.set_runner_pickup(
                USER,
                parse_id(RUNNER_ID)?,
                crate::runner_pickup::SetPickup {
                    paused,
                    base_revision,
                },
            )
        };
        set_pickup(&mut store, true, 1)?;
        assert!(matches!(
            store.finish_registered_admission(*before_pause, &assignment.run_key, Ok(vec![])),
            Err(Error::Conflict("runner pickup is paused"))
        ));
        assert!(matches!(
            plan(&mut store),
            Err(Error::Conflict("runner pickup is paused"))
        ));
        set_pickup(&mut store, false, 2)?;
        let agents::Admission::Pending(after_resume) = plan(&mut store)? else {
            anyhow::bail!("a refused admission must not have admitted the execution");
        };
        store.finish_registered_admission(*after_resume, &assignment.run_key, Ok(vec![]))?;
        assert!(matches!(plan(&mut store)?, agents::Admission::Replay(_)));
        Ok(())
    }

    #[test]
    fn registration_replay_and_claim_route_bind_the_run_project() -> anyhow::Result<()> {
        use shunt::runner_declaration::Declaration;
        const RUNNER: &str = "test-runner";
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let issue = recovery_tests::issue(&mut store);
        store.install_destination(
            "test-user",
            ReplacePolicy {
                base_revision: 1,
                source: "package shunt.routing\ndestination := {\"kind\":\"agent\",\"pairs\":[{\"model\":\"local-command\",\"effort\":\"fixed\"}]}".into(),
            },
        )?;
        let work = store.next_destination(PROJECT)?.unwrap();
        store.publish_destination(PROJECT, work.evaluate().unwrap())?;
        let generation = store.declare(RUNNER, None, Declaration::local_command())?;
        let registration = Register {
            request: Uuid::new_v4(),
            available: store.availability(generation)?.unwrap(),
        };
        let assignment = store.register_available(RUNNER, registration.clone())?;
        let run = assignment.run_id.to_string();
        let execution = Uuid::new_v4();
        let public_plan = |store: &mut Store| {
            store.plan_registered_admission(assignment.run_id, &assignment.run_key, execution)
        };
        let agents::Admission::Pending(before_change) = public_plan(&mut store)? else {
            anyhow::bail!("expected a configured reservation");
        };
        let agents::Admission::Pending(losing_start) = public_plan(&mut store)? else {
            anyhow::bail!("expected a second plan for the configured reservation");
        };

        // Only the internal fixture can seed a sibling project. The public adapter
        // continues to authenticate and register for the configured default.
        store.db.execute(
            "INSERT INTO projects(id,name,default_workflow_id)
             SELECT 'sibling','sibling',default_workflow_id FROM projects WHERE id=?",
            [PROJECT],
        )?;
        store.db.execute(
            "UPDATE issues SET project_id='sibling' WHERE id=?",
            [issue.to_string()],
        )?;
        store.db.execute(
            "UPDATE agent_routes SET project_id='sibling' WHERE issue_id=?",
            [issue.to_string()],
        )?;
        {
            let tx = store.db.unchecked_transaction()?;
            assert!(candidates(&tx, PROJECT, None, None, None)?.is_empty());
        }
        let replay = store.register_available(RUNNER, registration.clone())?;
        assert_eq!(replay.run_id, assignment.run_id);
        assert!(replay.run_key == assignment.run_key);

        // Keep the original request identity, with the sibling pending launch shape.
        store
            .db
            .execute("UPDATE runs SET agent_project='sibling' WHERE id=?", [&run])?;
        let before = |store: &Store| -> rusqlite::Result<(i64, i64, String, Option<String>)> {
            store.db.query_row(
                "SELECT (SELECT count(*) FROM runs), (SELECT count(*) FROM activity),
                        agent_project, execution_id FROM runs WHERE id=?",
                [&run],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
        };
        let registered = before(&store)?;
        let replay = store.register_available(RUNNER, registration);
        assert!(matches!(
            replay,
            Err(Error::Conflict(
                "launch request changed or is no longer live"
            ))
        ));
        assert_eq!(before(&store)?, registered);

        assert!(matches!(
            public_plan(&mut store),
            Err(Error::CapabilityUnavailable)
        ));
        assert!(matches!(
            store.finish_registered_admission(*before_change, &assignment.run_key, Ok(vec![])),
            Err(Error::CapabilityUnavailable)
        ));
        assert_eq!(before(&store)?, registered);
        let path = recovery_tests::local_git_fixture(&fixture);
        store.owner_context_put(
            "test-user",
            Some("sibling"),
            recovery_tests::repository_fixture_item("sibling", &path, Some("main")),
        )?;
        assert!(matches!(
            public_plan(&mut store),
            Err(Error::CapabilityUnavailable)
        ));
        store.admit_agent(
            assignment.run_id,
            &assignment.run_key,
            execution,
            |_| Ok(()),
        )?;
        store.declare(
            RUNNER,
            None,
            Declaration::local_command().with_enabled_agents(Some(vec![
                format!(
                    "sibling/{}/{}",
                    definitions::STARTER_WORKFLOW,
                    WorkflowStateId::IMPLEMENT.as_str()
                )
                .parse()
                .unwrap(),
            ])),
        )?;
        let admitted = before(&store)?;
        assert!(matches!(
            public_plan(&mut store)?,
            agents::Admission::Replay(_)
        ));
        store.finish_registered_admission(*losing_start, &assignment.run_key, Ok(vec![]))?;
        assert_eq!(before(&store)?, admitted);
        let set_pause = |store: &mut Store, project, base_revision, paused| {
            store.set_project_pickup(
                "test-user",
                Some(project),
                crate::project_pause::SetPickup {
                    base_revision,
                    paused,
                },
            )
        };
        let queue = |store: &mut Store| {
            store.agent_candidates(&assignment.run_key, assignment.run_id, execution)
        };
        let claim_request = Uuid::new_v4();
        let pickup = |store: &mut Store, candidate| {
            store.take_published_claim(
                &assignment.run_key,
                assignment.run_id,
                Claim {
                    execution_id: execution,
                    request: claim_request,
                    candidate,
                },
            )
        };

        allow_fixed_fixture(
            &mut store,
            "sibling",
            &[WorkflowStateId::IMPLEMENT.as_str()],
        )?;
        let candidates = queue(&mut store)?;
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].issue, issue);
        let candidate = candidates.into_iter().next().unwrap();
        let observed = serde_json::to_value(&candidate)?;
        set_pause(&mut store, "sibling", 1, true)?;
        assert!(!project_pause::paused(&store.db, PROJECT)?);
        assert!(queue(&mut store)?.is_empty());
        assert!(matches!(
            pickup(&mut store, candidate),
            Err(Error::Conflict("project agent pickup is paused"))
        ));

        set_pause(&mut store, PROJECT, 1, true)?;
        set_pause(&mut store, "sibling", 2, false)?;
        assert!(project_pause::paused(&store.db, PROJECT)?);
        let candidates = queue(&mut store)?;
        assert_eq!(candidates.len(), 1);
        assert_eq!(serde_json::to_value(&candidates[0])?, observed);
        let decision: String = store.db.query_row(
            "SELECT decision_id FROM agent_routes WHERE issue_id=?",
            [issue.to_string()],
            |row| row.get(0),
        )?;
        let claim = pickup(&mut store, candidates.into_iter().next().unwrap())?;
        let recorded: String = store.db.query_row(
            "SELECT route_observation FROM claims WHERE id=?",
            [claim.to_string()],
            |row| row.get(0),
        )?;
        assert_eq!(recorded, decision);
        let owned: bool = store.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM claims WHERE id=? AND run_id=? AND issue_id=? AND outcome IS NULL)",
            params![claim.to_string(), run, issue.to_string()],
            |row| row.get(0),
        )?;
        assert!(owned);
        Ok(())
    }

    #[test]
    fn destination_publication_is_project_scoped() -> anyhow::Result<()> {
        const SIBLING: &str = "sibling";
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let local_issue = Uuid::from_u128(1);
        let sibling_issue = Uuid::from_u128(2);
        store.db.execute(
            "INSERT INTO projects(id,name,default_workflow_id)
             SELECT ?1,?1,default_workflow_id FROM projects WHERE id='default'",
            [SIBLING],
        )?;
        for (project, issue) in [(PROJECT, local_issue), (SIBLING, sibling_issue)] {
            store.db.execute(
                "INSERT INTO issues(project_id,number,id,task)
                 VALUES (?,1,?,'shared state and issue number')",
                params![project, issue.to_string()],
            )?;
        }
        store.install_destination(
            "test-user",
            ReplacePolicy {
                base_revision: 1,
                source: r#"package shunt.routing
destination := {"kind":"agent","pairs":[{"model":"local-command","effort":"fixed"}]} if input.project.id == "sibling"
destination := {"kind":"external_actor","actor":"tracer"} if input.project.id == "default"
"#
                .into(),
            },
        )?;
        let evaluate = |store: &mut Store, project, expected| -> Result<Evaluated> {
            let evaluated = store
                .next_destination(project)?
                .unwrap()
                .evaluate()
                .unwrap();
            assert_eq!(evaluated.issue(), expected);
            Ok(evaluated)
        };
        let local = evaluate(&mut store, PROJECT, local_issue)?;
        store.publish_destination(PROJECT, local)?;
        let routes = |db: &Connection| -> anyhow::Result<Vec<(String, String, String)>> {
            Ok(db
                .prepare("SELECT issue_id,project_id,outcome FROM agent_routes ORDER BY issue_id")?
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?)
        };
        let expected_local = (
            local_issue.to_string(),
            PROJECT.into(),
            "external_actor".into(),
        );
        assert_eq!(routes(&store.db)?, std::slice::from_ref(&expected_local));
        let hold_configured_route = "UPDATE agent_routes
            SET outcome='actor_pickup_unsupported',target=NULL WHERE issue_id=?";
        let error = store
            .db
            .execute(hold_configured_route, [local_issue.to_string()])
            .expect_err("the configured project supports actor pickup");
        assert!(matches!(
            error,
            rusqlite::Error::SqliteFailure(error, _)
                if error.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_CHECK
        ));
        assert_eq!(routes(&store.db)?, std::slice::from_ref(&expected_local));

        // Backup verification runs the full SQLite integrity check.
        {
            let tx = store.db.unchecked_transaction()?;
            tx.pragma_update(None, "ignore_check_constraints", true)?;
            let written = tx.execute(hold_configured_route, [local_issue.to_string()]);
            tx.pragma_update(None, "ignore_check_constraints", false)?;
            assert_eq!(written?, 1);
            let integrity: String = tx.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
            assert_eq!(integrity, "CHECK constraint failed in agent_routes");
        }

        let foreign = evaluate(&mut store, SIBLING, sibling_issue)?;
        store.publish_destination(PROJECT, foreign)?;
        // Park this issue without changing its route observation.
        let parked = evaluate(&mut store, SIBLING, sibling_issue)?;
        store.db.execute(
            "UPDATE issues SET strikes=? WHERE id=?",
            params![STALL_LIMIT, sibling_issue.to_string()],
        )?;
        store.publish_destination(SIBLING, parked)?;
        assert_eq!(routes(&store.db)?, std::slice::from_ref(&expected_local));
        store.db.execute(
            "UPDATE issues SET strikes=0 WHERE id=?",
            [sibling_issue.to_string()],
        )?;
        let stale = evaluate(&mut store, SIBLING, sibling_issue)?;
        store.db.execute(
            "UPDATE issues SET version=2 WHERE id=?",
            [sibling_issue.to_string()],
        )?;
        store.publish_destination(SIBLING, stale)?;
        assert_eq!(routes(&store.db)?, std::slice::from_ref(&expected_local));

        let current = evaluate(&mut store, SIBLING, sibling_issue)?;
        store.publish_destination(SIBLING, current)?;
        assert_eq!(
            routes(&store.db)?,
            [
                expected_local,
                (sibling_issue.to_string(), SIBLING.into(), "agent".into())
            ]
        );
        let entered = store
            .db
            .prepare("SELECT issue_id, route_actor FROM activity WHERE kind='route_entered' ORDER BY sequence")?
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(
            entered,
            [
                (local_issue.to_string(), Some(ACTOR_NAME.into())),
                (sibling_issue.to_string(), None)
            ]
        );
        let later_issue = Uuid::from_u128(3);
        store.db.execute(
            "INSERT INTO issues(project_id,number,id,task) VALUES (?,2,?,'later agent work')",
            params![SIBLING, later_issue.to_string()],
        )?;
        for (base_revision, destination, outcome, target) in [
            (2, r#"{"kind":"any_actor"}"#, "any_actor", None),
            (
                3,
                r#"{"kind":"external_actor","actor":"tracer"}"#,
                "external_actor",
                Some("tracer"),
            ),
        ] {
            store.install_destination(
                "test-user",
                ReplacePolicy {
                    base_revision,
                    source: format!(
                        r#"package shunt.routing
destination := {destination} if input.issue.task == "shared state and issue number"
destination := {{"kind":"agent","pairs":[{{"model":"local-command","effort":"fixed"}}]}} if input.issue.task != "shared state and issue number"
"#
                    ),
                },
            )?;
            let actor = evaluate(&mut store, SIBLING, sibling_issue)?;
            let replay = evaluate(&mut store, SIBLING, sibling_issue)?;
            store.publish_destination(SIBLING, actor)?;
            let held = |db: &Connection| -> Result<(String, i64, Option<String>)> {
                Ok(db.query_row(
                    "SELECT decision_id,policy_revision,target FROM agent_routes
                     WHERE issue_id=? AND project_id=? AND outcome=? AND target IS ?",
                    params![sibling_issue.to_string(), SIBLING, outcome, target],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?)
            };
            let before = held(&store.db)?;
            assert_eq!(before.1, base_revision + 1);
            assert_eq!(before.2.as_deref(), target);
            store.publish_destination(SIBLING, replay)?;
            assert_eq!(held(&store.db)?, before);
            {
                let tx = store.db.unchecked_transaction()?;
                assert!(matches!(
                    agent_routes::inspect(&tx, sibling_issue, SIBLING, IssueStatus::Ready)?,
                    RouteView::Routed { .. }
                ));
                assert!(!tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM actor_route_projection WHERE issue_id=?)",
                    [sibling_issue.to_string()],
                    |row| row.get::<_, bool>(0)
                )?);
            }

            let agent = evaluate(&mut store, SIBLING, later_issue)?;
            store.publish_destination(SIBLING, agent)?;
            assert!(store.next_destination(SIBLING)?.is_none());
            assert_eq!(
                routes(&store.db)?,
                [
                    (sibling_issue.to_string(), SIBLING.into(), outcome.into()),
                    (later_issue.to_string(), SIBLING.into(), "agent".into()),
                ]
            );
        }
        store.db.execute(
            "UPDATE issues SET task='now agent work',version=version+1 WHERE id=?",
            [sibling_issue.to_string()],
        )?;
        let changed = evaluate(&mut store, SIBLING, sibling_issue)?;
        store.publish_destination(SIBLING, changed)?;
        assert!(store.next_destination(SIBLING)?.is_none());
        assert_eq!(
            routes(&store.db)?,
            [
                (sibling_issue.to_string(), SIBLING.into(), "agent".into()),
                (later_issue.to_string(), SIBLING.into(), "agent".into()),
            ]
        );

        let actor_events: i64 = store.db.query_row(
            "SELECT count(*) FROM actor_route_activity WHERE issue_id=?",
            [sibling_issue.to_string()],
            |row| row.get(0),
        )?;
        assert_eq!(actor_events, 0);
        Ok(())
    }

    #[test]
    fn qualified_actor_routing_fences_publication_and_captured_activity() -> anyhow::Result<()> {
        use external_project_grants::GrantRequest;
        const USER: &str = "test-user";
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let create = |store: &mut Store, project: &str| -> anyhow::Result<Uuid> {
            store.owner_create_project(
                USER,
                crate::project_pause::CreateProject {
                    id: project.into(),
                    name: project.into(),
                    workflow_id: definitions::STARTER_WORKFLOW,
                    workflow_revision: WORKFLOW_REVISION,
                },
            )?;
            let issue = Uuid::new_v4();
            store.db.execute(
                "INSERT INTO issues(project_id,number,id,task) VALUES (?,1,?,'named')",
                params![project, issue.to_string()],
            )?;
            Ok(issue)
        };
        let issue = create(&mut store, "ops")?;
        let foreign = create(&mut store, "ungranted")?;
        store.db.execute(
            "INSERT INTO issues(project_id,number,id,task) VALUES ('ops',2,?,'wildcard')",
            [Uuid::new_v4().to_string()],
        )?;
        store.install_destination(
            USER,
            ReplacePolicy {
                base_revision: 1,
                source: r#"package shunt.routing
destination := {"kind":"external_actor","actor":"tracer"} if input.issue.task == "named"
destination := {"kind":"any_actor"} if input.issue.task == "wildcard"
"#
                .into(),
            },
        )?;
        let drain = |store: &mut Store| -> anyhow::Result<()> {
            let mut scan = ActorRouteScan::default();
            for _ in 0..24 {
                match store.next_actor_destination(&mut scan)? {
                    ActorRouteTurn::Done => return Ok(()),
                    ActorRouteTurn::Continue => (),
                    ActorRouteTurn::Evaluate(project, work) => {
                        store.publish_destination(&project, work.evaluate().unwrap())?;
                    }
                }
            }
            anyhow::bail!("fixture scan did not finish")
        };
        let route = |store: &Store, issue: Uuid| -> rusqlite::Result<Option<(String, String)>> {
            store
                .db
                .query_row(
                    "SELECT a.decision_id,p.grant_id FROM agent_routes a JOIN actor_route_projection p USING(issue_id)
                     WHERE a.issue_id=? AND p.route_actor='tracer'",
                    [issue.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
        };

        assert_eq!(store.dispatch_projects().unwrap(), [PROJECT]);
        let original = store
            .fixture_set_external_project_grant(USER, 0, GrantRequest::Selected(&["ops".into()]))?
            .unwrap();
        let mut scan = ActorRouteScan::default();
        let ActorRouteTurn::Evaluate(_, stale) = store.next_actor_destination(&mut scan)? else {
            anyhow::bail!("missing initial evaluation");
        };
        let stale = stale.evaluate().unwrap();
        drain(&mut store)?;
        let first = route(&store, issue)?.unwrap();
        assert_eq!(first.1, original.grant_id.to_string());
        assert!(route(&store, foreign)?.is_none());
        assert_eq!(
            store.db.query_row(
                "SELECT outcome FROM agent_routes JOIN issues ON issue_id=id WHERE task='wildcard'",
                [],
                |row| row.get::<_, String>(0),
            )?,
            "any_actor"
        );

        let capture =
            |store: &Store, issue: Uuid| -> anyhow::Result<Option<(String, String, String)>> {
                store.db.execute(
                    "INSERT INTO activity(kind,actor,issue_id,issue_version,workflow_state)
                 SELECT 'comment_added','user',id,version,workflow_state FROM issues WHERE id=?",
                    [issue.to_string()],
                )?;
                Ok(store
                    .db
                    .query_row(
                        "SELECT k.actor,p.project_id,p.grant_id FROM actor_route_activity p
                          JOIN external_project_grants g USING(grant_id)
                          JOIN integration_key k ON k.id=g.integration_id WHERE p.sequence=?",
                        [store.db.last_insert_rowid()],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()?)
            };
        let project_event = |store: &Store, issue: Uuid| -> anyhow::Result<_> {
            capture(store, foreign)?;
            let sequence = store.db.last_insert_rowid();
            store.db.execute(
                "INSERT INTO activity_related(sequence,issue_id,kind,workflow_state,issue_version)
                 SELECT ?1,id,'blocker_changed',workflow_state,version FROM issues WHERE id=?2",
                params![sequence, issue.to_string()],
            )?;
            let attribution = store.db.query_row(
                "SELECT k.actor,p.project_id,p.grant_id FROM actor_route_activity p
                          JOIN external_project_grants g USING(grant_id)
                          JOIN integration_key k ON k.id=g.integration_id WHERE p.sequence=? AND p.issue_id=?",
                params![sequence, issue.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            ).optional()?;
            Ok((sequence, attribution))
        };
        let lineage =
            |grant: Uuid| Some((ACTOR_NAME.to_owned(), "ops".to_owned(), grant.to_string()));
        assert_eq!(capture(&store, issue)?, lineage(original.grant_id));
        let original_event = store.db.last_insert_rowid();
        assert!(capture(&store, foreign)?.is_none());
        let (related_event, related_lineage) = project_event(&store, issue)?;
        assert_eq!(related_lineage, lineage(original.grant_id));
        assert!(matches!(
            store.open_actor_activity("sk-she-test", true, None, None),
            Err(Error::Unauthorized)
        ));

        store.fixture_set_external_project_grant(USER, 1, GrantRequest::Selected(&[]))?;
        assert!(route(&store, issue)?.is_none());
        assert!(capture(&store, issue)?.is_none());
        assert!(project_event(&store, issue)?.1.is_none());
        let tx = store.db.unchecked_transaction()?;
        assert!(matches!(
            agent_routes::inspect(&tx, issue, "ops", IssueStatus::Ready)?,
            RouteView::Routed { .. }
        ));
        tx.commit()?;
        let regrant = store
            .fixture_set_external_project_grant(USER, 2, GrantRequest::All)?
            .unwrap();
        store.publish_destination("ops", stale)?;
        assert_eq!(
            route(&store, issue)?.unwrap().1,
            regrant.grant_id.to_string()
        );

        let later = create(&mut store, "later")?;
        drain(&mut store)?;
        let fresh = route(&store, issue)?.unwrap();
        assert_eq!(fresh.1, regrant.grant_id.to_string());
        assert_eq!(fresh.0, first.0);
        assert_eq!(
            route(&store, later)?.unwrap().1,
            regrant.grant_id.to_string()
        );
        assert_eq!(
            route(&store, foreign)?.unwrap().1,
            regrant.grant_id.to_string()
        );
        assert_eq!(capture(&store, issue)?, lineage(regrant.grant_id));
        assert_eq!(
            store.db.query_row(
                "SELECT k.actor,p.project_id,p.grant_id FROM actor_route_activity p
                 JOIN external_project_grants g USING(grant_id)
                 JOIN integration_key k ON k.id=g.integration_id WHERE p.sequence=?",
                [original_event],
                |row| Ok(Some((row.get(0)?, row.get(1)?, row.get(2)?))),
            )?,
            lineage(original.grant_id)
        );
        store.edit_issue_in_project(
            "ops",
            issue,
            Ok(crate::issue_edit::EditIssue {
                task: "named".into(),
                base_version: 1,
            }),
        )?;
        assert_eq!(
            store.db.query_row(
                "SELECT k.actor,p.project_id,p.grant_id FROM actor_route_activity p
                  JOIN activity a ON a.sequence=p.sequence JOIN external_project_grants g USING(grant_id)
                  JOIN integration_key k ON k.id=g.integration_id WHERE p.issue_id=? AND a.kind='route_exited'",
                [issue.to_string()],
                |row| Ok(Some((row.get(0)?, row.get(1)?, row.get(2)?))),
            )?,
            lineage(regrant.grant_id)
        );
        assert_eq!(store.db.query_row(
            "SELECT group_concat(kind, ',') FROM (
                SELECT kind FROM activity WHERE issue_id=? AND kind IN ('route_entered','route_exited')
                ORDER BY sequence
             )", [issue.to_string()], |row| row.get::<_, String>(0),
        )?, "route_entered,route_exited");
        external_project_grants::verify(&store.db)?;
        let tamper = store.db.unchecked_transaction()?;
        assert_eq!(
            tamper.execute(
                "UPDATE actor_route_activity SET grant_id=? WHERE sequence=?",
                params![regrant.grant_id.to_string(), related_event],
            )?,
            1
        );
        assert!(
            external_project_grants::verify(&tamper)
                .unwrap_err()
                .to_string()
                .contains("invalid qualified actor activity lineage")
        );
        tamper.rollback()?;
        assert_eq!(store.dispatch_projects().unwrap(), [PROJECT]);
        Ok(())
    }

    #[test]
    fn qualified_actor_publication_rejects_restored_generation_reuse() -> anyhow::Result<()> {
        use crate::backup;
        use external_project_grants::GrantRequest;
        const USER: &str = "test-user";
        const SIBLING: &str = "ops";
        let fixture = recovery_tests::Fixture::new();
        let scratch = tempfile::tempdir()?;
        let bundle = scratch.path().join("bundle");
        let restored = scratch.path().join("restored");
        let reference = schema_reference()?;
        let mut store = fixture.open();
        store.owner_create_project(
            USER,
            crate::project_pause::CreateProject {
                id: SIBLING.into(),
                name: "Operations".into(),
                workflow_id: definitions::STARTER_WORKFLOW,
                workflow_revision: WORKFLOW_REVISION,
            },
        )?;
        store.create_in_project(
            SIBLING,
            CreateIssue {
                workflow_id: None,
                title: "Same issue and policy across restores".into(),
                description: None,
                request_id: Uuid::new_v4(),

                blocked_by: Default::default(),
                blocks: Default::default(),
                duplicate_of: None,
            },
        )?;
        store.install_destination(
            USER,
            ReplacePolicy {
                base_revision: 1,
                source: r#"package shunt.routing
destination := {"kind":"external_actor","actor":"tracer"}
"#
                .into(),
            },
        )?;
        store.fixture_set_external_project_grant(USER, 0, GrantRequest::All)?;
        let before = store
            .next_destination(SIBLING)?
            .unwrap()
            .evaluate()
            .unwrap();
        store.publish_destination(SIBLING, before)?;
        drop(store);
        backup::backup(&fixture.path(), &bundle, &reference)?;

        let mut source = fixture.open();
        source.fixture_set_external_project_grant(USER, 1, GrantRequest::Selected(&[]))?;
        let source_grant = source
            .fixture_set_external_project_grant(USER, 2, GrantRequest::All)?
            .unwrap();
        let issue = parse_id(&source.db.query_row(
            "SELECT id FROM issues WHERE project_id=?",
            [SIBLING],
            |row| row.get::<_, String>(0),
        )?)?;
        let stale = {
            let tx = source.db.transaction()?;
            let work = Store::observe_destination(&tx, issue, SIBLING)?.unwrap();
            tx.commit()?;
            work.evaluate().unwrap()
        };
        let route_inputs = |store: &Store| -> rusqlite::Result<String> {
            store.db.query_row(
                "SELECT json_array(i.version,i.state_entry_version,i.project_id,i.workflow_id,
                                   i.workflow_state,h.revision,p.revision)
                 FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id
                 JOIN routing_policy p ON p.singleton=1 WHERE i.id=?",
                [issue.to_string()],
                |row| row.get(0),
            )
        };
        let source_inputs = route_inputs(&source)?;
        drop(source);

        let report = backup::restore(&bundle, &restored, &reference)?;
        let database = restored.join("shunt.sqlite");
        let mut store = fixture.open_path(&database);
        store.activate_restored(USER, report.restore.unwrap().restore_id, true)?;
        store.fixture_register_integration(USER)?;
        let grant = store
            .fixture_set_external_project_grant(USER, 2, GrantRequest::All)?
            .unwrap();
        assert_eq!(grant.generation, source_grant.generation);
        assert_eq!(grant.key_audit_id, source_grant.key_audit_id);
        assert_ne!(grant.grant_id, source_grant.grant_id);
        assert_eq!(route_inputs(&store)?, source_inputs);

        let high_water = activity::high_water(&store.db)?;
        store.publish_destination(SIBLING, stale)?;
        assert_eq!(activity::high_water(&store.db)?, high_water);
        let route_id = |store: &Store| -> rusqlite::Result<Option<String>> {
            store
                .db
                .query_row(
                    "SELECT grant_id FROM actor_route_projection WHERE issue_id=? AND route_actor='tracer'",
                    [issue.to_string()],
                    |row| row.get(0),
                )
                .optional()
        };
        assert_eq!(route_id(&store)?, None);
        let fresh = store
            .next_destination(SIBLING)?
            .unwrap()
            .evaluate()
            .unwrap();
        assert_eq!(fresh.issue(), issue);
        store.publish_destination(SIBLING, fresh)?;
        assert_eq!(route_id(&store)?, Some(grant.grant_id.to_string()));
        Ok(())
    }

    fn actor_scan_finishes_when_project_loses_eligibility(archive: bool) -> anyhow::Result<()> {
        use external_project_grants::GrantRequest;
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        for project in ["ops", "peer"] {
            store.owner_create_project(
                "test-user",
                crate::project_pause::CreateProject {
                    id: project.into(),
                    name: project.into(),
                    workflow_id: definitions::STARTER_WORKFLOW,
                    workflow_revision: WORKFLOW_REVISION,
                },
            )?;
            store.db.execute(
                "INSERT INTO issues(project_id,number,id,task) VALUES(?1,1,?2,'first'),(?1,2,?3,'second')",
                params![project,Uuid::new_v4().to_string(),Uuid::new_v4().to_string()],
            )?;
        }
        store.install_destination(
            "test-user",
            ReplacePolicy {
                base_revision: 1,
                source: "package shunt.routing\ndestination := {\"kind\":\"any_actor\"}".into(),
            },
        )?;
        let initially = if archive {
            vec!["ops".into(), "peer".into()]
        } else {
            vec!["ops".into()]
        };
        store.fixture_set_external_project_grant(
            "test-user",
            0,
            GrantRequest::Selected(&initially),
        )?;
        let mut scan = ActorRouteScan::default();
        assert!(matches!(store.next_actor_destination(&mut scan)?,
            ActorRouteTurn::Evaluate(project,_) if project=="ops"));
        if archive {
            store.set_project_pickup(
                "test-user",
                Some("ops"),
                crate::project_pause::SetPickup {
                    base_revision: 1,
                    paused: true,
                },
            )?;
            store.set_project_archived("test-user", Some("ops"), 1, true)?;
        } else {
            store.fixture_set_external_project_grant(
                "test-user",
                1,
                GrantRequest::Selected(&["peer".into()]),
            )?;
        }
        let mut peer = false;
        for _ in 0..8 {
            match store.next_actor_destination(&mut scan)? {
                ActorRouteTurn::Done => {
                    assert!(peer);
                    return Ok(());
                }
                ActorRouteTurn::Continue => (),
                ActorRouteTurn::Evaluate(project, evaluation) => {
                    assert_eq!(project, "peer");
                    peer = true;
                    store.publish_destination(&project, evaluation.evaluate().unwrap())?;
                }
            }
        }
        anyhow::bail!("withdrawn project kept the scan alive")
    }

    #[test]
    fn actor_scan_finishes_if_an_unfinished_project_loses_its_grant() -> anyhow::Result<()> {
        actor_scan_finishes_when_project_loses_eligibility(false)
    }

    #[test]
    fn actor_scan_finishes_if_an_unfinished_project_is_archived() -> anyhow::Result<()> {
        actor_scan_finishes_when_project_loses_eligibility(true)
    }

    #[test]
    fn qualified_actor_scan_bounds_sparse_turn_and_advances_other_project() -> anyhow::Result<()> {
        use external_project_grants::GrantRequest;
        const USER: &str = "test-user";
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        for project in ["a-sparse", "z-ready"] {
            store.owner_create_project(
                USER,
                crate::project_pause::CreateProject {
                    id: project.into(),
                    name: project.into(),
                    workflow_id: definitions::STARTER_WORKFLOW,
                    workflow_revision: WORKFLOW_REVISION,
                },
            )?;
        }
        store.fixture_set_external_project_grant(
            USER,
            0,
            GrantRequest::Selected(&["a-sparse".into(), "z-ready".into()]),
        )?;
        store.install_destination(
            USER,
            ReplacePolicy {
                base_revision: 1,
                source: r#"package shunt.routing
destination := {"kind":"external_actor","actor":"tracer"}
"#
                .into(),
            },
        )?;
        let sparse = Uuid::new_v4();
        let ready = Uuid::new_v4();
        store.db.execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<8192)
             INSERT INTO issues(project_id,number,id,task,strikes)
             SELECT 'a-sparse',i,printf('sparse-%d',i),'held',? FROM n",
            [STALL_LIMIT],
        )?;
        store.db.execute(
            "INSERT INTO issues(project_id,number,id,task)
             VALUES ('a-sparse',8193,?1,'match'),('z-ready',1,?2,'match')",
            params![sparse.to_string(), ready.to_string()],
        )?;
        let mut scan = ActorRouteScan::default();
        assert!(matches!(
            store.next_actor_destination(&mut scan)?,
            ActorRouteTurn::Continue
        ));
        assert_eq!(
            scan.issue_pages["a-sparse"].as_ref().unwrap().after,
            ACTOR_ROUTE_PAGE as i64
        );
        let ActorRouteTurn::Evaluate(_, work) = store.next_actor_destination(&mut scan)? else {
            anyhow::bail!("later project lost its turn");
        };
        assert_eq!(work.evaluate().unwrap().issue(), ready);
        let mut found = false;
        for _ in 0..(8192 / ACTOR_ROUTE_PAGE + 1) * 3 {
            let turn = store.next_actor_destination(&mut scan)?;
            assert!(!matches!(turn, ActorRouteTurn::Done));
            if let ActorRouteTurn::Evaluate(project, work) = turn {
                assert_eq!(project, "a-sparse");
                assert_eq!(work.evaluate().unwrap().issue(), sparse);
                found = true;
                break;
            }
        }
        assert!(found);
        Ok(())
    }

    #[test]
    fn qualified_actor_pass_defers_new_projects_and_issue_tails() -> anyhow::Result<()> {
        use external_project_grants::GrantRequest;
        const USER: &str = "test-user";
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let project = |store: &mut Store, id: &str| {
            store.owner_create_project(
                USER,
                crate::project_pause::CreateProject {
                    id: id.into(),
                    name: id.into(),
                    workflow_id: definitions::STARTER_WORKFLOW,
                    workflow_revision: WORKFLOW_REVISION,
                },
            )
        };
        let issue = |store: &mut Store, project: &str| {
            store.create_in_project(
                project,
                CreateIssue {
                    workflow_id: None,
                    title: "actor work".into(),
                    description: None,
                    request_id: Uuid::new_v4(),

                    blocked_by: Default::default(),
                    blocks: Default::default(),
                    duplicate_of: None,
                },
            )
        };
        store.fixture_set_external_project_grant(USER, 0, GrantRequest::All)?;
        project(&mut store, "a-first")?;
        issue(&mut store, "a-first")?;
        store.install_destination(
            USER,
            ReplacePolicy {
                base_revision: 1,
                source: r#"package shunt.routing
destination := {"kind":"external_actor","actor":"tracer"}
"#
                .into(),
            },
        )?;
        let mut scan = ActorRouteScan::default();
        let ActorRouteTurn::Evaluate(first, work) = store.next_actor_destination(&mut scan)? else {
            anyhow::bail!("first turn did not find the initial route");
        };
        assert_eq!(first, "a-first");
        store.publish_destination(&first, work.evaluate().unwrap())?;

        project(&mut store, "z-later")?;
        issue(&mut store, "z-later")?;
        let mut done = false;
        for _ in 0..6 {
            issue(&mut store, "a-first")?;
            match store.next_actor_destination(&mut scan)? {
                ActorRouteTurn::Done => {
                    done = true;
                    break;
                }
                ActorRouteTurn::Continue => (),
                ActorRouteTurn::Evaluate(_, _) => {
                    anyhow::bail!("post-cutoff work extended the pass")
                }
            }
        }
        assert!(done, "appends kept the pass open");
        let mut scan = ActorRouteScan::default();
        let ActorRouteTurn::Evaluate(first, _) = store.next_actor_destination(&mut scan)? else {
            anyhow::bail!("the new pass omitted an appended issue");
        };
        assert_eq!(first, "a-first");
        assert!(matches!(
            store.next_actor_destination(&mut scan)?,
            ActorRouteTurn::Continue
        ));
        let ActorRouteTurn::Evaluate(later, _) = store.next_actor_destination(&mut scan)? else {
            anyhow::bail!("the new pass omitted the new project");
        };
        assert_eq!(later, "z-later");
        Ok(())
    }

    #[test]
    fn destination_selection_seeks_in_default_project_number_order() {
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let first = Uuid::from_u128(2);
        store
            .db
            .execute_batch(
                "INSERT INTO projects(id,name,default_workflow_id)
                 SELECT 'sibling','sibling',default_workflow_id FROM projects WHERE id='default';
                 INSERT INTO issues(project_id,number,id,task)
                 VALUES('sibling',1,'00000000-0000-0000-0000-000000000001','other project');
                 WITH RECURSIVE numbers(n) AS (
                     VALUES(2) UNION ALL SELECT n+1 FROM numbers WHERE n<8192
                 )
                 INSERT INTO issues(project_id,number,id,task)
                 SELECT 'default',n,printf('00000000-0000-0000-0000-%012d',n),'default work'
                 FROM numbers;",
            )
            .unwrap();
        let evaluated = store
            .next_destination(PROJECT)
            .unwrap()
            .unwrap()
            .evaluate()
            .unwrap();
        assert_eq!(evaluated.issue(), first);
        let mut statement = store.db.prepare(&next_destination_sql()).unwrap();
        assert_eq!(
            statement
                .query_row([PROJECT], |row| row.get::<_, String>(0))
                .unwrap(),
            first.to_string()
        );
        assert_eq!(statement.get_status(rusqlite::StatementStatus::Sort), 0);
        let steps = statement.get_status(rusqlite::StatementStatus::VmStep);
        assert!(steps < 1024, "destination selection used {steps} VM steps");
        drop(statement);

        let tx = store.db.transaction().unwrap();
        // A stale route stamp must not pull a sibling issue into the default queue.
        tx.execute_batch(
            "INSERT INTO agent_routes(
                 issue_id,issue_version,state_entry_version,project_id,workflow_id,state_id,
                 workflow_revision,policy_revision,decision_id,outcome,pairs
             )
             SELECT i.id,i.version,i.state_entry_version,'default',i.workflow_id,i.workflow_state,
                    h.revision,p.revision,i.id,'agent','[{\"model\":\"local-command\",\"effort\":\"fixed\"}]'
             FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id
             CROSS JOIN routing_policy p WHERE i.number<=2",
        )
        .unwrap();
        let queue = candidates(&tx, PROJECT, None, None, None).unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].issue, first);
    }

    fn publish_all(store: &mut Store, project: &str) -> anyhow::Result<()> {
        while let Some(work) = store.next_destination(project)? {
            store.publish_destination(project, work.evaluate().unwrap())?;
        }
        Ok(())
    }

    fn pair(model: &str, effort: &str) -> agent_settings::Pair {
        agent_settings::Pair {
            model: model.into(),
            effort: effort.into(),
        }
    }

    type ProfileSpec<'a> = (&'a str, u16, &'a [(&'a str, &'a str)]);

    fn multi_pair_declaration(
        sequence: u64,
        total_slots: u16,
        groups: &[ProfileSpec<'_>],
    ) -> anyhow::Result<Declaration> {
        let groups: Vec<_> = groups
            .iter()
            .map(|(id, slots, pairs)| {
                let pairs: Vec<_> = pairs
                    .iter()
                    .map(|(model, effort)| {
                        json!({"model": model, "effort": effort, "harness": "local-command"})
                    })
                    .collect();
                json!({"id": id, "slots": slots, "pairs": pairs})
            })
            .collect();
        Ok(serde_json::from_value(json!({
            "version": 1,
            "sequence": sequence,
            "total_slots": total_slots,
            "groups": groups,
        }))?)
    }

    #[test]
    fn malformed_agent_destination_policies_hold_issues_invalid() -> anyhow::Result<()> {
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let issue = recovery_tests::issue(&mut store);
        for (revision, invalid_destination) in [
            (1, r#"{"kind":"agent"}"#),
            (2, r#"{"kind":"agent","pairs":[]}"#),
            (
                3,
                r#"{"kind":"agent","pairs":{{"model":"astra","effort":"high"}}}"#,
            ),
            (
                4,
                r#"{"kind":"agent","pairs":[{"model":" ","effort":"high"}]}"#,
            ),
        ] {
            store.install_destination(
                "test-user",
                ReplacePolicy {
                    base_revision: revision,
                    source: format!("package shunt.routing\ndestination := {invalid_destination}"),
                },
            )?;
            publish_all(&mut store, PROJECT)?;
            let shown = store.show_project_issue("test-user", PROJECT, "1")?;
            assert_eq!(shown["issue_id"], issue.to_string());
            assert_eq!(shown["route"], json!({"kind":"held","reason":"invalid"}));
            assert_eq!(shown["hold_reason"], "route_invalid");
            assert!(shown["pickup_hold_reason"].is_null());
            let generation = store.declare(
                "test-runner",
                None,
                multi_pair_declaration(revision as u64, 1, &[("astra", 1, &[("astra", "high")])])?,
            )?;
            assert!(store.availability(generation)?.is_none());
        }
        Ok(())
    }

    #[test]
    fn ordered_pair_selection_fallback_and_admission_recheck() -> anyhow::Result<()> {
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let state = WorkflowStateId::IMPLEMENT.as_str();
        let first = recovery_tests::issue(&mut store);
        store.set_agent_pairs(
            "test-user",
            PROJECT,
            parse_id(state)?,
            agent_settings::SetPairs {
                base_revision: 1,
                pairs: vec![pair("astra", "high"), pair("sol", "medium")],
            },
        )?;
        store.install_destination(
            "test-user",
            ReplacePolicy {
                base_revision: 1,
                source: r#"package shunt.routing
destination := {"kind":"agent","pairs":[{"model":"astra","effort":"high"},{"model":"sol","effort":"medium"}]}"#.into(),
            },
        )?;
        publish_all(&mut store, PROJECT)?;

        // Runner offering both prefers the first listed pair.
        let both_gen = store.declare(
            "test-runner",
            None,
            multi_pair_declaration(
                1,
                2,
                &[
                    ("sol-group", 1, &[("sol", "medium")]),
                    ("astra-group", 1, &[("astra", "high")]),
                ],
            )?,
        )?;
        let sol_key = format!("sk-shn-{}", "71".repeat(32));
        let sol_runner = store.register_runner(
            "test-user",
            crate::runner_registration::Register {
                name: "sol runner".into(),
                bearer: sol_key.clone(),
            },
        )?;
        let sol_gen = store.declare(
            &sol_key,
            None,
            multi_pair_declaration(1, 1, &[("sol-group", 1, &[("sol", "medium")])])?,
        )?;

        // A second runner offering only sol/medium does not wait for the runner with astra/high.
        let sol_offer = store.availability_for(sol_runner.id, sol_gen)?.unwrap();
        let sol_run = store.register_available(
            &sol_key,
            Register {
                request: Uuid::new_v4(),
                available: sol_offer,
            },
        )?;
        assert_eq!(
            (sol_run.model.as_str(), sol_run.effort.as_str()),
            ("sol", "medium")
        );
        store.cancel_agent("test-user", sol_run.run_id)?;

        // Primary runner offers both and chooses first listed astra/high.
        let astra_offer = store.availability(both_gen)?.unwrap();
        let astra_run = store.register_available(
            "test-runner",
            Register {
                request: Uuid::new_v4(),
                available: astra_offer,
            },
        )?;
        assert_eq!(
            (astra_run.model.as_str(), astra_run.effort.as_str()),
            ("astra", "high")
        );
        store.cancel_agent("test-user", astra_run.run_id)?;

        // Unlisted pairs never fall back, even when state and runner share another pair.
        store.install_destination(
            "test-user",
            ReplacePolicy {
                base_revision: 2,
                source: r#"package shunt.routing
destination := {"kind":"agent","pairs":[{"model":"other","effort":"low"}]}"#
                    .into(),
            },
        )?;
        publish_all(&mut store, PROJECT)?;
        assert!(store.availability(both_gen)?.is_none());

        // Re-enable [astra/high, sol/medium], reserve sol/medium, then remove sol/medium from the route before start.
        store.install_destination(
            "test-user",
            ReplacePolicy {
                base_revision: 3,
                source: r#"package shunt.routing
destination := {"kind":"agent","pairs":[{"model":"astra","effort":"high"},{"model":"sol","effort":"medium"}]}"#.into(),
            },
        )?;
        publish_all(&mut store, PROJECT)?;
        let reserved_sol = store.register_available(
            &sol_key,
            Register {
                request: Uuid::new_v4(),
                available: store.availability_for(sol_runner.id, sol_gen)?.unwrap(),
            },
        )?;
        store.install_destination(
            "test-user",
            ReplacePolicy {
                base_revision: 4,
                source: r#"package shunt.routing
destination := {"kind":"agent","pairs":[{"model":"astra","effort":"high"}]}"#
                    .into(),
            },
        )?;
        publish_all(&mut store, PROJECT)?;
        let exec = Uuid::new_v4();
        assert!(matches!(
            store.plan_registered_admission(reserved_sol.run_id, &reserved_sol.run_key, exec),
            Err(Error::CapabilityUnavailable)
        ));
        let shown = store.show_project_issue("test-user", PROJECT, "1")?;
        assert_eq!(shown["issue_id"], first.to_string());
        Ok(())
    }

    #[test]
    fn route_hold_diagnostics_distinguish_not_allowed_from_unavailable() -> anyhow::Result<()> {
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let state = WorkflowStateId::IMPLEMENT.as_str();
        let other_state = Uuid::from_u128(91);
        store.db.execute(
            "INSERT INTO workflow_states(revision,id,kind,name,position)
             SELECT revision,?1,'active','Other',2 FROM workflow_heads WHERE id=?2",
            params![
                other_state.to_string(),
                definitions::STARTER_WORKFLOW.to_string()
            ],
        )?;
        recovery_tests::issue(&mut store);
        store.set_agent_pairs(
            "test-user",
            PROJECT,
            parse_id(state)?,
            agent_settings::SetPairs {
                base_revision: 1,
                pairs: vec![pair("sol", "medium")],
            },
        )?;
        store.install_destination(
            "test-user",
            ReplacePolicy {
                base_revision: 1,
                source: r#"package shunt.routing
destination := {"kind":"agent","pairs":[{"model":"astra","effort":"high"}]}"#
                    .into(),
            },
        )?;
        publish_all(&mut store, PROJECT)?;
        let _generation = store.declare(
            "test-runner",
            None,
            multi_pair_declaration(1, 1, &[("sol", 1, &[("sol", "medium")])])?,
        )?;
        let not_allowed = store.show_project_issue("test-user", PROJECT, "1")?;
        assert_eq!(not_allowed["pickup_hold_reason"], "agent_pair_not_allowed");
        assert_eq!(not_allowed["hold_reason"], "agent_pair_not_allowed");

        // Now state allows both, but the connected runner only has a sol/medium slot.
        store.set_agent_pairs(
            "test-user",
            PROJECT,
            parse_id(state)?,
            agent_settings::SetPairs {
                base_revision: 2,
                pairs: vec![pair("astra", "high"), pair("sol", "medium")],
            },
        )?;
        let unavailable = store.show_project_issue("test-user", PROJECT, "1")?;
        assert_eq!(unavailable["pickup_hold_reason"], "agent_pair_unavailable");
        assert_eq!(unavailable["hold_reason"], "agent_pair_unavailable");

        // Even when a runner declares astra/high + sol/medium, an occupied astra/high slot in another
        // state leaves no matching free slot for this issue.
        let generation = store.declare(
            "test-runner",
            None,
            multi_pair_declaration(
                2,
                2,
                &[
                    ("astra", 1, &[("astra", "high")]),
                    ("sol", 1, &[("sol", "medium")]),
                ],
            )?,
        )?;
        store.set_agent_pairs(
            "test-user",
            PROJECT,
            other_state,
            agent_settings::SetPairs {
                base_revision: 0,
                pairs: vec![pair("astra", "high")],
            },
        )?;
        store.db.execute(
            "INSERT INTO issues(number,id,task,workflow_state) VALUES (2,?,'other',?)",
            params![Uuid::new_v4().to_string(), other_state.to_string()],
        )?;
        store.install_destination(
            "test-user",
            ReplacePolicy {
                base_revision: 2,
                source: r#"package shunt.routing
destination := {"kind":"agent","pairs":[{"model":"astra","effort":"high"}]}"#
                    .into(),
            },
        )?;
        publish_all(&mut store, PROJECT)?;
        // Make this issue oldest so the same public scheduling path picks it.
        store
            .db
            .execute("UPDATE issues SET pickup_since=1 WHERE number=2", [])?;
        let other_offer = Availability {
            instance_id: None,
            generation,
            project_id: PROJECT.into(),
            workflow: definitions::STARTER_WORKFLOW.into(),
            state: other_state.to_string(),
        };
        let other_run = store.register_available(
            "test-runner",
            Register {
                request: Uuid::new_v4(),
                available: other_offer,
            },
        )?;
        assert_eq!(other_run.model, "astra");
        let slot_occupied = store.show_project_issue("test-user", PROJECT, "1")?;
        assert_eq!(
            slot_occupied["pickup_hold_reason"],
            "agent_pair_unavailable"
        );
        Ok(())
    }

    #[test]
    fn compatible_candidates_filter_before_queue_page_limit() -> anyhow::Result<()> {
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let state = WorkflowStateId::IMPLEMENT.as_str();
        store.set_agent_pairs(
            "test-user",
            PROJECT,
            parse_id(state)?,
            agent_settings::SetPairs {
                base_revision: 1,
                pairs: vec![pair("sol", "medium"), pair("astra", "high")],
            },
        )?;
        for n in 1..=40 {
            let task = if n <= 35 { "sol-only" } else { "astra-ok" };
            store.db.execute(
                "INSERT INTO issues(number,id,task,workflow_state) VALUES (?1,?2,?3,?4)",
                params![n, format!("00000000-0000-4000-8000-{n:012}"), task, state],
            )?;
        }
        store.install_destination(
            "test-user",
            ReplacePolicy {
                base_revision: 1,
                source: r#"package shunt.routing
destination := {"kind":"agent","pairs":[{"model":"sol","effort":"medium"}]} if input.issue.task == "sol-only"
destination := {"kind":"agent","pairs":[{"model":"astra","effort":"high"}]} if input.issue.task == "astra-ok"
"#.into(),
            },
        )?;
        publish_all(&mut store, PROJECT)?;
        let generation = store.declare(
            "test-runner",
            None,
            multi_pair_declaration(1, 1, &[("astra", 1, &[("astra", "high")])])?,
        )?;
        let run = store.register_available(
            "test-runner",
            Register {
                request: Uuid::new_v4(),
                available: store.availability(generation)?.unwrap(),
            },
        )?;
        assert_eq!(run.model, "astra");
        let exec = Uuid::new_v4();
        store.admit_registered(run.run_id, &run.run_key, exec)?;
        let queue = store.agent_candidates(&run.run_key, run.run_id, exec)?;
        let numbers: Vec<_> = queue.iter().map(|c| c.number).collect();
        assert_eq!(numbers, vec![36, 37, 38, 39, 40]);
        Ok(())
    }

    #[test]
    fn pair_rerouting_rejects_mismatch_at_same_version_while_preserving_replay_and_live_claims()
    -> anyhow::Result<()> {
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let state = WorkflowStateId::IMPLEMENT.as_str();
        let first = recovery_tests::issue(&mut store);
        let second = recovery_tests::issue(&mut store);
        store.set_agent_pairs(
            "test-user",
            PROJECT,
            parse_id(state)?,
            agent_settings::SetPairs {
                base_revision: 1,
                pairs: vec![pair("sol", "medium"), pair("astra", "high")],
            },
        )?;
        store.install_destination(
            "test-user",
            ReplacePolicy {
                base_revision: 1,
                source: r#"package shunt.routing
destination := {"kind":"agent","pairs":[{"model":"sol","effort":"medium"},{"model":"astra","effort":"high"}]}"#.into(),
            },
        )?;
        publish_all(&mut store, PROJECT)?;
        let generation = store.declare(
            "test-runner",
            None,
            multi_pair_declaration(1, 1, &[("astra", 1, &[("astra", "high")])])?,
        )?;
        let run = store.register_available(
            "test-runner",
            Register {
                request: Uuid::new_v4(),
                available: store.availability(generation)?.unwrap(),
            },
        )?;
        assert_eq!(run.model, "astra");
        let exec = Uuid::new_v4();
        store.admit_registered(run.run_id, &run.run_key, exec)?;

        // List position is a launch preference only: second-listed astra/high claims Issue 1.
        let claim_req = Uuid::new_v4();
        let claim_body = || Claim {
            execution_id: exec,
            request: claim_req,
            candidate: Candidate {
                issue: first,
                number: 1,
                version: 1,
            },
        };
        let claim_id = store.take_published_claim(&run.run_key, run.run_id, claim_body())?;

        // Policy changes pair list to [sol/medium] only; neither Issue 1 nor Issue 2 increments version.
        store.install_destination(
            "test-user",
            ReplacePolicy {
                base_revision: 2,
                source: r#"package shunt.routing
destination := {"kind":"agent","pairs":[{"model":"sol","effort":"medium"}]}"#
                    .into(),
            },
        )?;
        publish_all(&mut store, PROJECT)?;

        // Queue excludes Issue 2 and claiming Issue 2 at unchanged version=1 fails.
        assert!(
            store
                .agent_candidates(&run.run_key, run.run_id, exec)?
                .is_empty()
        );
        assert!(matches!(
            store.take_published_claim(
                &run.run_key,
                run.run_id,
                Claim {
                    execution_id: exec,
                    request: Uuid::new_v4(),
                    candidate: Candidate {
                        issue: second,
                        number: 2,
                        version: 1,
                    },
                },
            ),
            Err(Error::Conflict(
                "issue is not currently routed to this run's model and effort"
            ))
        ));

        // Claim replay and existing live-claim workflow/action still succeed after pair-list change.
        assert_eq!(
            store.take_published_claim(&run.run_key, run.run_id, claim_body())?,
            claim_id
        );
        let wf = store.claim_workflow(run.run_id, &run.run_key, exec, claim_id)?;
        assert_eq!(wf.view.version, 1);
        let receipt = store.claim_action(
            run.run_id,
            &run.run_key,
            exec,
            claim_id,
            "complete",
            TakeClaimAction {
                base_version: 1,
                evidence_versions: vec![],
                workflow_revision: WORKFLOW_REVISION,
            },
        )?;
        assert_eq!(
            serde_json::to_value(receipt)?["state"],
            WorkflowStateId::DONE.as_str()
        );
        Ok(())
    }

    fn fixed_policy(store: &mut Store) -> anyhow::Result<()> {
        store.install_destination(
            "test-user",
            ReplacePolicy {
                base_revision: 1,
                source: r#"package shunt.routing
destination := {"kind":"agent","pairs":[{"model":"local-command","effort":"fixed"}]}"#
                    .into(),
            },
        )?;
        publish_all(store, PROJECT)
    }

    #[test]
    fn first_claim_and_quiet_windows_apply_to_launches_not_claims_or_replays() -> anyhow::Result<()>
    {
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        for _ in 0..3 {
            recovery_tests::issue(&mut store);
        }
        fixed_policy(&mut store)?;
        let generation = store.declare(
            "test-runner",
            None,
            multi_pair_declaration(1, 2, &[("local", 2, &[("local-command", "fixed")])])?,
        )?;
        let original = Register {
            request: Uuid::new_v4(),
            available: store.availability(generation)?.unwrap(),
        };
        let run = store.register_available("test-runner", original.clone())?;
        assert!(store.availability(generation)?.is_none());
        assert_eq!(
            store.register_available("test-runner", original)?.run_id,
            run.run_id
        );
        let execution = Uuid::new_v4();
        store.admit_registered(run.run_id, &run.run_key, execution)?;
        let beat = |store: &mut Store| -> anyhow::Result<()> {
            store.ownership(
                run.run_id,
                "test-runner",
                OwnershipReport {
                    execution_id: execution,
                    observation: Ownership::Live,
                },
            )?;
            Ok(())
        };
        fixture.at(200);
        beat(&mut store)?;
        fixture.at(299);
        assert!(store.availability(generation)?.is_none());
        fixture.at(300);
        assert!(store.availability(generation)?.is_some());
        let first = store
            .agent_candidates(&run.run_key, run.run_id, execution)?
            .remove(0);
        let req = Uuid::new_v4();
        let claim = || Claim {
            execution_id: execution,
            request: req,
            candidate: Candidate {
                issue: first.issue,
                number: first.number,
                version: first.version,
            },
        };
        let id = store.take_published_claim(&run.run_key, run.run_id, claim())?;
        assert!(store.availability(generation)?.is_none());
        fixture.at(410);
        let second = store
            .agent_candidates(&run.run_key, run.run_id, execution)?
            .remove(0);
        store.take_published_claim(
            &run.run_key,
            run.run_id,
            Claim {
                execution_id: execution,
                request: Uuid::new_v4(),
                candidate: second,
            },
        )?;
        fixture.at(430);
        beat(&mut store)?;
        fixture.at(600);
        assert_eq!(
            store.take_published_claim(&run.run_key, run.run_id, claim())?,
            id
        );
        fixture.at(709);
        assert!(store.availability(generation)?.is_none());
        fixture.at(710);
        assert!(store.availability(generation)?.is_some());
        Ok(())
    }

    #[test]
    fn two_runners_cannot_commit_stale_offers_for_one_new_issue() -> anyhow::Result<()> {
        let fixture = recovery_tests::Fixture::new();
        let mut first = fixture.open();
        recovery_tests::issue(&mut first);
        fixed_policy(&mut first)?;
        let g1 = first.declare("test-runner", None, Declaration::local_command())?;
        let key = format!("sk-shn-{}", "cf".repeat(32));
        let alt = first.register_runner(
            "test-user",
            crate::runner_registration::Register {
                name: "other".into(),
                bearer: key.clone(),
            },
        )?;
        let g2 = first.declare(&key, None, Declaration::local_command())?;
        let r1 = Register {
            request: Uuid::new_v4(),
            available: first.availability(g1)?.unwrap(),
        };
        let r2 = Register {
            request: Uuid::new_v4(),
            available: first.availability_for(alt.id, g2)?.unwrap(),
        };
        // Both requests already observed the offer. Race them through the same
        // Store lock used by the server; the committed reservation is rechecked.
        let store = std::sync::Mutex::new(first);
        let barrier = std::sync::Barrier::new(2);
        let (a, b) = std::thread::scope(|scope| {
            let a = scope.spawn(|| {
                barrier.wait();
                store.lock().unwrap().register_available("test-runner", r1)
            });
            barrier.wait();
            let b = store.lock().unwrap().register_available(&key, r2);
            (a.join().unwrap(), b)
        });
        let mut successes = 0;
        for result in [a, b] {
            match result {
                Ok(_) => successes += 1,
                Err(Error::Conflict("work is no longer available")) => (),
                Err(err) => return Err(err.into()),
            }
        }
        assert_eq!(successes, 1);
        let first = store.into_inner().unwrap();
        let rows: i64 = first.db.query_row(
            "SELECT count(*) FROM runs WHERE agent_launch_request IS NOT NULL",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(rows, 1);
        Ok(())
    }

    #[test]
    fn an_agent_route_keeps_its_age_across_edits_but_not_an_ineligible_interval()
    -> anyhow::Result<()> {
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let issue = recovery_tests::issue(&mut store);
        fixed_policy(&mut store)?;
        let waiting = |store: &Store| -> anyhow::Result<i64> {
            Ok(store.db.query_row(
                "SELECT pickup_since FROM issues WHERE id=?",
                [issue.to_string()],
                |row| row.get(0),
            )?)
        };
        assert_eq!(waiting(&store)?, 1000);
        for (at, base, destination, expected) in [
            (30, 2, json!({"kind":"agent","pairs":[FIXED_CHOICE]}), 1000),
            (50, 3, json!({"kind":"any_user"}), 0),
            (60, 4, json!({"kind":"agent","pairs":[FIXED_CHOICE]}), 1060),
        ] {
            fixture.at(at);
            store.install_destination(
                "test-user",
                ReplacePolicy {
                    base_revision: base,
                    source: format!("package shunt.routing\ndestination := {destination}"),
                },
            )?;
            publish_all(&mut store, PROJECT)?;
            assert_eq!(waiting(&store)?, expected);
        }
        Ok(())
    }

    #[test]
    fn uncovered_work_precedes_older_covered_work_and_a_busy_profile_can_fall_back()
    -> anyhow::Result<()> {
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        store.set_agent_pairs(
            "test-user",
            PROJECT,
            parse_id(WorkflowStateId::IMPLEMENT.as_str())?,
            agent_settings::SetPairs {
                base_revision: 1,
                pairs: vec![pair("astra", "high"), pair("sol", "medium")],
            },
        )?;
        store.install_destination(
            "test-user",
            ReplacePolicy {
                base_revision: 1,
                source: r#"package shunt.routing
destination := {"kind":"agent","pairs":[{"model":"astra","effort":"high"},{"model":"sol","effort":"medium"}]} if input.issue.task == "either"
destination := {"kind":"agent","pairs":[{"model":"sol","effort":"medium"}]} if input.issue.task == "sol only""#.into(),
            },
        )?;
        let create = |store: &mut Store, title: &str| -> anyhow::Result<Uuid> {
            let issue = store
                .create(
                    "test-user",
                    None,
                    CreateIssue {
                        workflow_id: None,
                        request_id: Uuid::new_v4(),
                        title: title.into(),
                        description: None,
                        blocked_by: Default::default(),
                        blocks: Default::default(),
                        duplicate_of: None,
                    },
                )?
                .issue_id;
            publish_all(store, PROJECT)?;
            Ok(issue)
        };
        let either = create(&mut store, "either")?;
        let generation = store.declare(
            "test-runner",
            None,
            multi_pair_declaration(
                1,
                2,
                &[
                    ("primary", 1, &[("astra", "high")]),
                    ("fallback", 1, &[("sol", "medium")]),
                ],
            )?,
        )?;
        let register = |store: &mut Store, gen_id| -> anyhow::Result<Assignment> {
            Ok(store.register_available(
                "test-runner",
                Register {
                    request: Uuid::new_v4(),
                    available: store.availability(gen_id)?.expect("eligible work"),
                },
            )?)
        };
        let first = register(&mut store, generation)?;
        assert_eq!(first.model, "astra");
        let exec = Uuid::new_v4();
        store.admit_registered(first.run_id, &first.run_key, exec)?;
        fixture.at(45);
        let newer = create(&mut store, "sol only")?;
        // An Astra reservation does not delay a Sol-only issue in the same state.
        let immediate = store
            .ranked_availability_for(parse_id(RUNNER_ID)?, generation)?
            .unwrap();
        assert_eq!(immediate.rank.issue_id(), newer.to_string());
        fixture.at(200);
        store.ownership(
            first.run_id,
            "test-runner",
            OwnershipReport {
                execution_id: exec,
                observation: Ownership::Live,
            },
        )?;
        // After the grace window, compare ranks, not just whether work can be offered.
        fixture.at(301);
        let chosen = store
            .ranked_availability_for(parse_id(RUNNER_ID)?, generation)?
            .unwrap();
        assert_eq!(chosen.rank.issue_id(), newer.to_string());
        // Once the newer issue is parked, the same free profile can serve the older
        // work, although its first policy preference is already fully occupied.
        store.db.execute(
            "UPDATE issues SET manually_parked=1 WHERE id=?",
            [newer.to_string()],
        )?;
        let next = store
            .ranked_availability_for(parse_id(RUNNER_ID)?, generation)?
            .unwrap();
        assert_eq!(next.rank.issue_id(), either.to_string());
        let fallback = register(&mut store, generation)?;
        assert_eq!(fallback.model, "sol");
        Ok(())
    }

    #[test]
    fn an_unconsented_live_run_does_not_cover_or_pace_another_members_issue() -> anyhow::Result<()>
    {
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let member = format!("sk-shu-{}", "ab".repeat(32));
        let member_fp = hex::encode(execution_access::fingerprint(&member).unwrap());
        store.grant_member("test-user", "second".into(), &member_fp)?;
        let key = format!("sk-shn-{}", "cd".repeat(32));
        let named = store.register_runner(
            &member,
            crate::runner_registration::Register {
                name: "personal".into(),
                bearer: key.clone(),
            },
        )?;
        let generation = store.declare(&key, None, Declaration::local_command())?;
        let first = recovery_tests::issue(&mut store);
        let consent = store.issue_consent(&member, Some(PROJECT), first)?;
        store.set_issue_consent(
            &member,
            Some(PROJECT),
            first,
            crate::issue_consent::SetConsent {
                base_version: consent.version,
                allowed: true,
            },
        )?;
        fixed_policy(&mut store)?;
        let live = store.register_available(
            &key,
            Register {
                request: Uuid::new_v4(),
                available: store.availability_for(named.id, generation)?.unwrap(),
            },
        )?;
        store.admit_registered(live.run_id, &live.run_key, Uuid::new_v4())?;
        let next = recovery_tests::issue(&mut store);
        let consent = store.issue_consent("test-user", Some(PROJECT), next)?;
        if !consent.allowed {
            store.set_issue_consent(
                "test-user",
                Some(PROJECT),
                next,
                crate::issue_consent::SetConsent {
                    base_version: consent.version,
                    allowed: true,
                },
            )?;
        }
        publish_all(&mut store, PROJECT)?;
        assert_eq!(
            store.show("test-user", next)?["pickup_hold_reason"],
            "agent_pair_unavailable"
        );
        // The first run is still inside its first-claim grace, but only for the
        // first issue. The owner gets an immediate offer for the second one.
        let owner_gen = store.declare("test-runner", None, Declaration::local_command())?;
        let selected = store
            .ranked_availability_for(parse_id(RUNNER_ID)?, owner_gen)?
            .unwrap();
        assert_eq!(selected.rank.issue_id(), next.to_string());
        Ok(())
    }

    #[test]
    fn only_admitted_runs_cover_work_across_a_workflow_revision() -> anyhow::Result<()> {
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let issue = recovery_tests::issue(&mut store);
        fixed_policy(&mut store)?;
        let original = store.declare("test-runner", None, Declaration::local_command())?;
        let other_key = format!("sk-shn-{}", "f0".repeat(32));
        let other = store.register_runner(
            "test-user",
            crate::runner_registration::Register {
                name: "replacement".into(),
                bearer: other_key.clone(),
            },
        )?;
        let second = store.declare(
            &other_key,
            None,
            multi_pair_declaration(1, 2, &[("local", 2, &[("local-command", "fixed")])])?,
        )?;
        let stale = store.register_available(
            "test-runner",
            Register {
                request: Uuid::new_v4(),
                available: store.availability(original)?.unwrap(),
            },
        )?;
        assert!(store.availability_for(other.id, second)?.is_none());
        let rename = |store: &mut Store, name: &str| -> anyhow::Result<()> {
            let id = definitions::STARTER_WORKFLOW;
            let mut current = store.owner_workflow("test-user", id, None)?;
            current.name = name.into();
            store.edit_workflow("test-user", id, &serde_json::to_vec(&current)?)?;
            publish_all(store, PROJECT)
        };
        rename(&mut store, "First edit")?;
        assert!(matches!(
            store.admit_registered(stale.run_id, &stale.run_key, Uuid::new_v4()),
            Err(Error::Conflict("registered workflow definition changed"))
        ));
        // A different runner can reserve immediately, inside the stale run's grace.
        let fresh = store.register_available(
            &other_key,
            Register {
                request: Uuid::new_v4(),
                available: store.availability_for(other.id, second)?.unwrap(),
            },
        )?;
        let execution = Uuid::new_v4();
        store.admit_registered(fresh.run_id, &fresh.run_key, execution)?;
        rename(&mut store, "Second edit")?;
        // An already-admitted compatible execution still covers and can claim.
        assert!(store.availability_for(other.id, second)?.is_none());
        let candidate = store
            .agent_candidates(&fresh.run_key, fresh.run_id, execution)?
            .remove(0);
        assert_eq!(candidate.issue, issue);
        store.take_published_claim(
            &fresh.run_key,
            fresh.run_id,
            Claim {
                execution_id: execution,
                request: Uuid::new_v4(),
                candidate,
            },
        )?;
        Ok(())
    }

    #[test]
    fn pickup_age_uses_a_common_clock_even_when_store_recovery_clocks_differ() -> anyhow::Result<()>
    {
        let older = recovery_tests::Fixture::new();
        let newer = recovery_tests::Fixture::new();
        older.at(80_000);
        newer.at(20);
        let shared = runner_backoff::Clock::anchored(0)?;
        let baseline = shared.now();
        let publish = |fixture: &recovery_tests::Fixture| -> anyhow::Result<i64> {
            let mut store = fixture.open();
            store.set_deployment_backoff_clock(shared);
            let issue = recovery_tests::issue(&mut store);
            fixed_policy(&mut store)?;
            Ok(store.db.query_row(
                "SELECT pickup_since FROM issues WHERE id=?",
                [issue.to_string()],
                |row| row.get(0),
            )?)
        };
        let first = publish(&older)?;
        let second = publish(&newer)?;
        assert!(baseline <= first && first <= second && second <= shared.now());
        Ok(())
    }

    #[test]
    fn restart_preserves_cross_instance_pickup_order_after_clock_rollback() -> anyhow::Result<()> {
        let first = recovery_tests::Fixture::new();
        let second = recovery_tests::Fixture::new();
        let deployment = runner_backoff::Clock::anchored(0)?;
        let prior = deployment.now() + 3600;
        {
            let mut store = first.open();
            let issue = recovery_tests::issue(&mut store);
            fixed_policy(&mut store)?;
            store.db.execute(
                "UPDATE issues SET pickup_since=?1 WHERE id=?2",
                params![prior, issue.to_string()],
            )?;
        }
        let older = first.open();
        let mut newer = second.open();
        let common = Store::restored_pickup_clock(deployment, [&older, &newer])?;
        newer.set_deployment_backoff_clock(deployment);
        newer.set_deployment_pickup_clock(common);
        let issue = recovery_tests::issue(&mut newer);
        fixed_policy(&mut newer)?;
        let age: i64 = newer.db.query_row(
            "SELECT pickup_since FROM issues WHERE id=?",
            [issue.to_string()],
            |row| row.get(0),
        )?;
        assert!(age > prior);
        assert!(newer.runner_backoff_now() < prior);
        Ok(())
    }

    #[test]
    fn target_reservation_rechecks_the_leading_issue_not_only_its_state() -> anyhow::Result<()> {
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let first = recovery_tests::issue(&mut store);
        fixed_policy(&mut store)?;
        let runner = parse_id(RUNNER_ID)?;
        let generation = store.declare("test-runner", None, Declaration::local_command())?;
        let observed = store.ranked_availability_for(runner, generation)?.unwrap();
        store.db.execute(
            "UPDATE issues SET manually_parked=1 WHERE id=?",
            [first.to_string()],
        )?;
        assert!(store.ranked_availability_for(runner, generation)?.is_none());
        fixture.at(10);
        let later = recovery_tests::issue(&mut store);
        publish_all(&mut store, PROJECT)?;
        let request = Register {
            request: Uuid::new_v4(),
            available: observed.available,
        };
        for stale in [GlobalRanking::NoOffer, GlobalRanking::Winner(observed.rank)] {
            assert!(matches!(
                store.register_ranked_available("test-runner", request.clone(), stale),
                Err(Error::Conflict("work is no longer available"))
            ));
        }
        let current = store.ranked_availability_for(runner, generation)?.unwrap();
        assert_eq!(current.rank.issue_id(), later.to_string());
        let run = store.register_ranked_available(
            "test-runner",
            request.clone(),
            GlobalRanking::Winner(current.rank),
        )?;
        // An empty global scan does not retroactively invalidate a committed receipt.
        assert_eq!(
            store
                .register_ranked_available("test-runner", request, GlobalRanking::NoOffer)?
                .run_id,
            run.run_id
        );
        Ok(())
    }

    #[test]
    fn backup_and_restore_preserve_ordered_agent_pairs_and_validate_pairs() -> anyhow::Result<()> {
        let fixture = recovery_tests::Fixture::new();
        let reference = crate::store::schema_reference()?;
        let first = {
            let mut store = fixture.open();
            let first = store
                .create(
                    "test-user",
                    None,
                    CreateIssue {
                        workflow_id: None,
                        request_id: Uuid::new_v4(),
                        title: "forward".into(),
                        description: None,
                        blocked_by: Default::default(),
                        blocks: Default::default(),
                        duplicate_of: None,
                    },
                )?
                .issue_id;
            let _second = store.create(
                "test-user",
                None,
                CreateIssue {
                    workflow_id: None,
                    request_id: Uuid::new_v4(),
                    title: "reversed".into(),
                    description: None,
                    blocked_by: Default::default(),
                    blocks: Default::default(),
                    duplicate_of: None,
                },
            )?;
            store.install_destination(
                "test-user",
                ReplacePolicy {
                    base_revision: 1,
                    source: r#"package shunt.routing
destination := {"kind":"agent","pairs":[{"model":"sol","effort":"medium"},{"model":"astra","effort":"high"}]} if input.issue.task == "forward"
destination := {"kind":"agent","pairs":[{"model":"astra","effort":"high"},{"model":"sol","effort":"medium"}]} if input.issue.task == "reversed"
"#.into(),
                },
            )?;
            publish_all(&mut store, PROJECT)?;
            first
        };

        let scratch = tempfile::tempdir()?;
        let bundle = scratch.path().join("bundle");
        let restored = scratch.path().join("restored");
        crate::backup::backup(&fixture.path(), &bundle, &reference)?;
        let report = crate::backup::restore(&bundle, &restored, &reference)?;
        assert!(report.restore.is_some());

        let restored_store = fixture.open_path(&restored.join("shunt.sqlite"));
        let inspect = |number: &str| {
            restored_store
                .show_project_issue("test-user", PROJECT, number)
                .unwrap()
        };
        assert_eq!(
            inspect("1")["route"],
            json!({"kind":"agent","pairs":[{"model":"sol","effort":"medium"},{"model":"astra","effort":"high"}]})
        );
        assert_eq!(
            inspect("2")["route"],
            json!({"kind":"agent","pairs":[{"model":"astra","effort":"high"},{"model":"sol","effort":"medium"}]})
        );

        // Corrupt pairs JSON with duplicate entries (passes SQL CHECK array syntax, fails domain validation).
        restored_store.db.execute(
            "UPDATE agent_routes SET pairs=? WHERE issue_id=?",
            params![
                r#"[{"model":"sol","effort":"medium"},{"model":"sol","effort":"medium"}]"#,
                first.to_string()
            ],
        )?;
        assert!(crate::backup::validate(&restored_store.db, &reference).is_err());
        Ok(())
    }
}
