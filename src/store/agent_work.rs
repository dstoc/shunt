//! Store adapter for the one-project state-agent cutover.
use super::agent_routes::{self, Evaluated, Evaluation, Hold, Published, RouteView};
use super::*;
use shunt::claim_lifecycle::{IssueStatus, STALL_LIMIT};
use shunt::runner_declaration::EnabledAgent;
use shunt_policy::Destination;

pub(crate) const PROJECT: &str = "default";
// Agent pickup, actor route validity and retry resume share these gates.
pub(super) const ACTIVE_UNHELD: &str = "s.kind='active' AND i.duplicate_of IS NULL
    AND NOT EXISTS(SELECT 1 FROM claims c WHERE c.issue_id=i.id AND c.outcome IS NULL)
    AND NOT EXISTS(SELECT 1 FROM direct_blockers b WHERE b.dependent=i.id AND NOT b.complete AND NOT b.withdrawn)";

pub(super) fn ready_predicate() -> String {
    format!("{ACTIVE_UNHELD} AND i.strikes<{}", STALL_LIMIT.get())
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub(crate) struct Candidate {
    pub issue: Uuid,
    pub number: i64,
    pub version: i64,
    pub entry: i64,
    pub decision: Uuid,
}

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
pub(crate) struct Availability {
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

fn route_status(tx: &Transaction<'_>, issue: Uuid) -> Result<IssueStatus> {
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

fn candidates(
    tx: &Transaction<'_>,
    project: &str,
    workflow: Option<&str>,
    state: Option<&str>,
    enabled_agents: Option<&[EnabledAgent]>,
) -> Result<Vec<Candidate>> {
    // The declaration is bounded by the wire limit. Apply its tuple set
    // inside the number-ordered query, before taking a page.
    let sql = format!(
        "SELECT i.id,i.number,i.version,i.state_entry_version,r.decision_id
         FROM issues i JOIN current_workflow_states s ON (s.workflow_id,s.id)=(i.workflow_id,i.workflow_state)
         JOIN agent_routes r ON r.issue_id=i.id JOIN routing_policy p ON p.singleton=1
         WHERE {} AND i.project_id=?1 AND r.project_id=i.project_id
         AND r.outcome='agent' AND p.source IS NOT NULL
         AND (r.issue_version,r.state_entry_version,r.workflow_id,r.state_id,r.workflow_revision,r.policy_revision)
           =(i.version,i.state_entry_version,i.workflow_id,i.workflow_state,s.revision,p.revision)
         AND (?2 IS NULL OR i.workflow_id=?2) AND (?3 IS NULL OR i.workflow_state=?3)
         AND (?4 IS NULL OR (i.project_id,i.workflow_id,i.workflow_state) IN (
             SELECT value->>'project_id',value->>'workflow',value->>'state' FROM json_each(?4)
         ))
         ORDER BY i.number LIMIT 32",
         ready_predicate()
    );
    let mut query = tx.prepare(&sql)?;
    let enabled = enabled_agents.map(serde_json::to_string).transpose()?;
    let rows = query.query_map(params![project, workflow, state, enabled], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get::<_, String>(4)?,
        ))
    })?;
    rows.map(|row| {
        let (issue, number, version, entry, decision) = row?;
        Ok(Candidate {
            issue: parse_id(&issue)?,
            number,
            version,
            entry,
            decision: parse_id(&decision)?,
        })
    })
    .collect()
}

pub(super) const ACTOR_NAME: &str = "tracer";

pub(super) fn actor_route(tx: &Transaction<'_>, issue: Uuid) -> Result<Option<Uuid>> {
    Ok(
        match agent_routes::inspect(tx, issue, PROJECT, route_status(tx, issue)?)? {
            RouteView::Routed {
                decision,
                destination: Destination::ExternalActor { actor },
            } if actor == ACTOR_NAME => Some(decision),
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
        Destination::AnyActor => Some(ACTOR_NAME.into()),
        _ => None,
    };
    tx.execute(
        "INSERT INTO activity(kind,actor,issue_id,workflow_state,issue_version,route_actor)
         SELECT ?1,'server',id,?2,version,?3 FROM issues WHERE id=?4",
        params![kind, membership.state, actor, issue.to_string()],
    )?;
    Ok(())
}

impl Store {
    pub(crate) fn active_generation(&self, generation: Uuid) -> bool {
        self.connection
            .revision()
            .is_some_and(|(id, _)| id == generation)
    }

    pub(crate) fn next_destination(&mut self, project: &str) -> Result<Option<Evaluation>> {
        let tx = self.db.transaction()?;
        let next: Option<String> = tx
            .query_row(&next_destination_sql(), [project], |row| row.get(0))
            .optional()?;
        let Some(issue) = next else { return Ok(None) };
        let issue = parse_id(&issue)?;
        Ok(agent_routes::observe(
            &tx,
            issue,
            project,
            IssueStatus::Ready,
            &[],
            &json!({}),
        )?)
    }

    pub(crate) fn publish_destination(
        &mut self,
        project: &str,
        evaluated: Evaluated,
    ) -> Result<()> {
        // A held observation completes the scan without creating actor membership
        // that withdrawal triggers would later treat as an actor exit.
        let evaluated = if project == PROJECT {
            evaluated
        } else {
            evaluated.hold_external_actor()
        };
        let issue = evaluated.issue();
        let tx = self.db.transaction()?;
        if let Published::Current(Some(change)) =
            agent_routes::publish(&tx, project, route_status(&tx, issue)?, evaluated)?
        {
            if let Some(before) = change.before {
                route_event(&tx, issue, "route_exited", before)?;
            }
            if let Some(after) = change.after {
                route_event(&tx, issue, "route_entered", after)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn destination_policy(&self, key: &str) -> Result<Policy> {
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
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
        if !self.keys.user(key) {
            return Err(Error::Unauthorized);
        }
        let tx = self.db.transaction()?;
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

    pub(crate) fn route_hold(&self, issue: &str) -> Result<Option<&'static str>> {
        let tx = self.db.unchecked_transaction()?;
        let issue = parse_id(issue)?;
        Ok(
            match agent_routes::inspect(&tx, issue, PROJECT, route_status(&tx, issue)?)? {
                RouteView::Held(Hold::MissingPolicy) => Some("missing_policy"),
                RouteView::Held(Hold::Pending) => Some("route_pending"),
                RouteView::Held(Hold::Undefined) => Some("route_undefined"),
                RouteView::Held(Hold::Conflicting) => Some("route_conflicting"),
                RouteView::Held(Hold::Invalid) => Some("route_invalid"),
                RouteView::Held(Hold::EvaluationFailed) => Some("route_evaluation_failed"),
                RouteView::Held(Hold::ActorPickupUnsupported) => Some("actor_pickup_unsupported"),
                RouteView::Routed {
                    destination: Destination::Agent,
                    ..
                } if project_pause::paused(&tx)? => Some("project_pickup_paused"),
                RouteView::Routed { .. } | RouteView::Ineligible => None,
            },
        )
    }

    pub(crate) fn availability(&self, generation: Uuid) -> Result<Option<Availability>> {
        if self.connection.revision().map(|(generation, _)| generation) != Some(generation) {
            return Ok(None);
        }
        let tx = self.db.unchecked_transaction()?;
        if restore::identity(&tx)?.is_some()
            || project_pause::paused(&tx)?
            || self.repository.is_err()
            || self.connection.claim_group(FIXED_CHOICE, &[]).is_none()
        {
            return Ok(None);
        }
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE runner=? AND
            ((finish IS NULL AND recovery IS NULL) OR stop_pending=1))",
            [RUNNER_ID],
            |r| r.get::<_, bool>(0),
        )? {
            return Ok(None);
        }
        let scopes = self
            .connection
            .declaration()
            .and_then(|d| d.enabled_agents());
        let Some(next) = candidates(&tx, PROJECT, None, None, scopes)?
            .into_iter()
            .next()
        else {
            return Ok(None);
        };
        Ok(Some(tx.query_row(
            "SELECT project_id, workflow_id, workflow_state FROM issues WHERE id=?",
            [next.issue.to_string()],
            |row| {
                Ok(Availability {
                    generation,
                    project_id: row.get(0)?,
                    workflow: row.get(1)?,
                    state: row.get(2)?,
                })
            },
        )?))
    }

    pub(crate) fn register_available(&mut self, key: &str, body: Register) -> Result<Assignment> {
        self.runner(key)?;
        let Availability {
            generation,
            project_id,
            workflow,
            state,
        } = body.available;
        if !self.active_generation(generation) {
            return Err(Error::CapabilityUnavailable);
        }
        // The registration transaction uses this same configured project for
        // both fresh work and the comparison with an existing run.
        if project_id != PROJECT {
            return Err(Error::Conflict(
                "offer project is not configured for dispatch",
            ));
        }
        let group = self
            .connection
            .claim_group(FIXED_CHOICE, &[])
            .ok_or(Error::CapabilityUnavailable)?
            .to_owned();
        let connection = self.connection.clone();
        let run = self.register_agent(
            key,
            body.request,
            &workflow,
            &state,
            &group,
            |(tx, project)| {
                project_pause::allow_pickup(tx)?;
                if !connection
                    .declaration()
                    .is_some_and(|d| d.permits_agent(project, &workflow, &state))
                    || candidates(tx, project, Some(&workflow), Some(&state), None)?.is_empty()
                {
                    return Err(Error::Conflict("work is no longer available"));
                }
                Ok(())
            },
        )?;
        Ok(Assignment {
            run_id: run,
            run_key: self.keys.issue(run),
            model: FIXED_CHOICE.model.into(),
            effort: FIXED_CHOICE.effort.into(),
        })
    }

    pub(crate) fn finish_registered_admission(
        &mut self,
        plan: agents::AdmissionPlan,
        key: &str,
        repository: Result<Option<Repository>>,
    ) -> Result<()> {
        let connection = self.connection.clone();
        let id = plan.run.to_string();
        self.finish_agent_admission(plan, key, repository, |tx| {
            project_pause::allow_pickup(tx)?;
            if !dispatch::pending_can_start(tx, &connection, &id)? {
                return Err(Error::CapabilityUnavailable);
            }
            let (project, workflow, state): (String, String, String) = tx.query_row(
                "SELECT agent_project,agent_workflow,agent_state FROM runs WHERE id=?",
                [&id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            if !connection
                .declaration()
                .is_some_and(|d| d.permits_agent(&project, &workflow, &state))
                || candidates(tx, &project, Some(&workflow), Some(&state), None)?.is_empty()
            {
                return Err(Error::CapabilityUnavailable);
            }
            Ok(())
        })?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn admit_registered(&mut self, id: Uuid, key: &str, execution: Uuid) -> Result<()> {
        if let agents::Admission::Pending(plan) = self.plan_agent_admission(id, key, execution)? {
            let repository = plan.resolve_repository();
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
        let connection = self.connection.clone();
        self.with_agent_launch(run, key, execution, |tx, _, _| {
            if project_pause::paused(tx)? {
                return Ok(Vec::new());
            }
            let (project, workflow, state): (String, String, String) = tx.query_row(
                "SELECT agent_project,agent_workflow,agent_state FROM runs WHERE id=?",
                [run.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            // A disconnect did not previously hide the queue. A declared
            // withdrawal still must hide it while the declaration is active.
            if connection
                .declaration()
                .is_some_and(|d| !d.permits_agent(&project, &workflow, &state))
            {
                return Ok(Vec::new());
            }
            candidates(tx, &project, Some(&workflow), Some(&state), None)
        })
    }

    pub(crate) fn take_published_claim(
        &mut self,
        key: &str,
        run: Uuid,
        body: Claim,
    ) -> Result<Uuid> {
        let supported = self.connection.claim_group(FIXED_CHOICE, &[]).is_some();
        let connection = self.connection.clone();
        let c = body.candidate;
        self.claim_issue(
            run,
            key,
            body.execution_id,
            agents::ClaimRequest {
                request: body.request,
                route: Some(c.decision),
                issue: c.issue,
                entry: c.entry,
                version: c.version,
            },
            |tx, stamp| {
                project_pause::allow_pickup(tx)?;
                if !supported || !connection.declaration().is_some_and(|d| d.permits_agent(stamp.project, stamp.workflow, stamp.state)) {
                    return Err(Error::CapabilityUnavailable);
                }
                let work: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM workflow_states WHERE revision=? AND id=? AND kind='active')",
                    params![stamp.workflow_revision,stamp.state], |row| row.get(0),
                )?;
                if !work { return Err(Error::Conflict("state is unavailable for agent pickup")); }
                if !matches!(
                    agent_routes::check(
                        tx,
                        stamp.request.issue,
                        stamp.project,
                        route_status(tx, stamp.request.issue)?,
                        c.decision
                    )?,
                    Some(Destination::Agent)
                ) {
                    return Err(Error::Conflict("destination observation changed"));
                }
                Ok(())
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn availability_skips_disabled_states_before_limiting_candidates() -> anyhow::Result<()> {
        let fixture = recovery_tests::Fixture::new();
        let mut store = fixture.open();
        let enabled = Uuid::new_v4();
        store.db.execute(
            "INSERT INTO workflow_states(revision,id,kind,name,position)
             SELECT revision,?1,'active','Enabled',2 FROM workflow_heads WHERE id=?2",
            params![
                enabled.to_string(),
                definitions::STARTER_WORKFLOW.to_string()
            ],
        )?;
        store.db.execute(
            "WITH RECURSIVE numbers(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM numbers WHERE n<34)
             INSERT INTO issues(number,id,task,workflow_state)
             SELECT n,printf('00000000-0000-0000-0000-%012d',n),'fixture',
                     CASE WHEN n=34 THEN ?1 ELSE ?2 END FROM numbers",
            params![enabled.to_string(), WorkflowStateId::IMPLEMENT.as_str()],
        )?;
        store.db.execute_batch(
            "INSERT INTO agent_routes(
                 issue_id,issue_version,state_entry_version,project_id,workflow_id,state_id,
                 workflow_revision,policy_revision,decision_id,outcome
             )
             SELECT i.id,i.version,i.state_entry_version,i.project_id,i.workflow_id,i.workflow_state,
                    h.revision,p.revision,i.id,'agent'
             FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id CROSS JOIN routing_policy p;",
        )?;
        let declaration = shunt::runner_declaration::Declaration::local_command()
            .with_enabled_agents(vec![
                format!("default/{}/{enabled}", definitions::STARTER_WORKFLOW)
                    .parse()
                    .unwrap(),
            ]);
        let generation = store.declare("test-runner", None, declaration)?;
        let offer = store
            .availability(generation)?
            .expect("enabled state beyond the first page");
        assert_eq!(offer.state, enabled.to_string());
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
                source: "package shunt.routing\ndestination := {\"kind\":\"agent\"}".into(),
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

        let execution = Uuid::new_v4();
        store.admit_registered(assignment.run_id, &assignment.run_key, execution)?;
        let candidates =
            store.agent_candidates(&assignment.run_key, assignment.run_id, execution)?;
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].issue, issue);
        let claim = store.take_published_claim(
            &assignment.run_key,
            assignment.run_id,
            Claim {
                execution_id: execution,
                request: Uuid::new_v4(),
                candidate: candidates.into_iter().next().unwrap(),
            },
        )?;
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
destination := {"kind":"agent"} if input.project.id == "sibling"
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
        for (base_revision, destination) in [
            (2, r#"{"kind":"any_actor"}"#),
            (3, r#"{"kind":"external_actor","actor":"tracer"}"#),
        ] {
            store.install_destination(
                "test-user",
                ReplacePolicy {
                    base_revision,
                    source: format!(
                        r#"package shunt.routing
destination := {destination} if input.issue.task == "shared state and issue number"
destination := {{"kind":"agent"}} if input.issue.task != "shared state and issue number"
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
                     WHERE issue_id=? AND project_id=? AND outcome='actor_pickup_unsupported'",
                    params![sibling_issue.to_string(), SIBLING],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?)
            };
            let before = held(&store.db)?;
            assert_eq!(before.1, base_revision + 1);
            assert_eq!(before.2, None);
            store.publish_destination(SIBLING, replay)?;
            assert_eq!(held(&store.db)?, before);
            {
                let tx = store.db.unchecked_transaction()?;
                assert_eq!(
                    agent_routes::inspect(&tx, sibling_issue, SIBLING, IssueStatus::Ready)?,
                    RouteView::Held(Hold::ActorPickupUnsupported)
                );
            }

            let agent = evaluate(&mut store, SIBLING, later_issue)?;
            store.publish_destination(SIBLING, agent)?;
            assert!(store.next_destination(SIBLING)?.is_none());
            assert_eq!(
                routes(&store.db)?,
                [
                    (
                        sibling_issue.to_string(),
                        SIBLING.into(),
                        "actor_pickup_unsupported".into()
                    ),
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
            "SELECT count(*) FROM activity WHERE issue_id=? AND route_actor IS NOT NULL",
            [sibling_issue.to_string()],
            |row| row.get(0),
        )?;
        assert_eq!(actor_events, 0);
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
                 workflow_revision,policy_revision,decision_id,outcome
             )
             SELECT i.id,i.version,i.state_entry_version,'default',i.workflow_id,i.workflow_state,
                    h.revision,p.revision,i.id,'agent'
             FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id
             CROSS JOIN routing_policy p WHERE i.number<=2",
        )
        .unwrap();
        let queue = candidates(&tx, PROJECT, None, None, None).unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].issue, first);
    }
}
