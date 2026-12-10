//! Rank launch opportunities, not assignments. A claim is never paced.
use super::*;

const FIRST_CLAIM_SECONDS: i64 = 300;
const QUIET_SECONDS: i64 = 300;

#[derive(Clone, Copy)]
pub(super) struct Now {
    pub(super) work: i64,
    pub(super) backoff: i64,
}

#[derive(Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct Rank {
    covered: bool,
    waiting_since: i64,
    issue: String,
}

#[cfg(test)]
impl Rank {
    pub(super) fn issue_id(&self) -> &str {
        &self.issue
    }
}

pub(crate) struct RankedOffer {
    pub(crate) rank: Rank,
    pub(crate) available: Availability,
    pub(super) pairs: String,
}

#[derive(serde::Serialize)]
struct Cover {
    model: String,
    effort: String,
    // None means this runner does not need per-issue consent.
    user: Option<String>,
    paced: bool,
}

struct Scope<'a> {
    project: &'a str,
    workflow: &'a str,
    state: &'a str,
}

/// Only include runs that could still use their launch or claim authority.
/// Per-issue pair matching and personal consent are applied by the candidate query.
fn live_cover(
    db: &Connection,
    scope: &Scope<'_>,
    connections: &BTreeMap<Uuid, RunnerConnection>,
    now: Now,
) -> Result<Vec<Cover>> {
    let mut query = db.prepare_cached(
        "SELECT a.id,a.runner,a.execution_id IS NULL,
                (SELECT timestamp FROM activity t WHERE t.run_id=a.id AND t.kind IN ('agent_registered','issue_claimed') AND t.kind='agent_registered'),
                (SELECT max(timestamp) FROM activity t WHERE t.run_id=a.id AND t.kind IN ('agent_registered','issue_claimed') AND t.kind='issue_claimed')
         FROM runs a WHERE a.issue_id IS NULL AND a.finish IS NULL AND a.recovery IS NULL
           AND (a.agent_project,a.agent_workflow,a.agent_state)=(?1,?2,?3)
           AND coalesce(a.reconcile_deadline,a.owner_deadline,a.assignment_deadline)>?4
           AND (a.execution_id IS NOT NULL OR EXISTS(
               SELECT 1 FROM current_workflow_states s
               WHERE (s.workflow_id,s.id)=(a.agent_workflow,a.agent_state)
                 AND s.kind='active' AND s.revision=json_extract(a.launch,'$.workflow_revision')))",
    )?;
    let mut rows = query.query(params![
        scope.project,
        scope.workflow,
        scope.state,
        now.work
    ])?;
    let mut covers = Vec::new();
    while let Some(row) = rows.next()? {
        let run: String = row.get(0)?;
        let runner = parse_id(&row.get::<_, String>(1)?)?;
        let pending: bool = row.get(2)?;
        let registered: i64 = row.get(3)?;
        let last_claim: Option<i64> = row.get(4)?;
        let Some(connection) = connections.get(&runner) else {
            continue;
        };
        if !connection
            .declaration()
            .is_some_and(|d| permits_agent(d, scope.project, scope.workflow, scope.state))
            || runner_pickup::paused(db, runner)?
            || !runner_supports_capability(db, &run, scope.project, connection)?
            || (pending
                && (runner_backoff::active(db, runner, now.backoff)?
                    || !dispatch::pending_can_start(db, connection, runner, &run)?))
        {
            continue;
        }
        let user = match execution_access::runner_consent_user(db, runner) {
            Ok(user) => user,
            Err(Error::Unauthorized) => continue,
            Err(err) => return Err(err),
        };
        match runner_registry::require_settlement_generation(db, &run) {
            Ok(()) => (),
            Err(Error::Unauthorized) => continue,
            Err(err) => return Err(err),
        }
        let (model, effort, _, _) = Store::registered_capability(db, &run)?;
        covers.push(Cover {
            model,
            effort,
            user,
            paced: match last_claim {
                Some(claim) => now.work < claim.saturating_add(QUIET_SECONDS),
                None => now.work < registered.saturating_add(FIRST_CLAIM_SECONDS),
            },
        });
    }
    Ok(covers)
}

pub(super) fn covers_issue(
    db: &Connection,
    scope: (&str, &str, &str),
    issue: Uuid,
    pairs: &[ModelEffort<'_>],
    connections: &BTreeMap<Uuid, RunnerConnection>,
    now: Now,
) -> Result<bool> {
    let scope = Scope {
        project: scope.0,
        workflow: scope.1,
        state: scope.2,
    };
    for cover in live_cover(db, &scope, connections, now)? {
        if pairs.contains(&ModelEffort {
            model: &cover.model,
            effort: &cover.effort,
        }) && has_consent(db, issue, cover.user.as_deref())?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn has_consent(db: &Connection, issue: Uuid, user: Option<&str>) -> Result<bool> {
    let Some(user) = user else { return Ok(true) };
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM issue_runner_opt_ins WHERE (issue_id,user_id)=(?,?))",
        params![issue.to_string(), user],
        |r| r.get(0),
    )?)
}

pub(super) fn candidate_query(personal: bool) -> String {
    // An indexed seek per permitted state, never a scan over other states or projects.
    // On personal runners start with that user's opt-ins, not all possible issues.
    let (source, consent, ordering) = if personal {
        (
            "issue_runner_opt_ins opt INDEXED BY personal_launch_candidates CROSS JOIN issues i ON i.id=opt.issue_id",
            "AND (opt.project_id,opt.workflow_id,opt.state_id,opt.user_id)=(?1,?2,?3,?7)",
            "opt.pickup_since,opt.issue_id",
        )
    } else {
        (
            "issues i INDEXED BY launch_candidates_by_wait",
            "",
            "i.pickup_since,i.id",
        )
    };
    format!(
        "SELECT i.pickup_since,i.id,r.pairs FROM {source}
         CROSS JOIN current_workflow_states s ON (s.workflow_id,s.id)=(i.workflow_id,i.workflow_state)
         CROSS JOIN agent_routes r ON r.issue_id=i.id CROSS JOIN routing_policy p ON p.singleton=1
         WHERE (i.project_id,i.workflow_id,i.workflow_state)=(?1,?2,?3) {consent}
           AND {} AND r.outcome='agent' AND p.source IS NOT NULL
           AND (r.project_id,r.issue_version,r.state_entry_version,r.workflow_id,r.state_id,r.workflow_revision,r.policy_revision)
             =(i.project_id,i.version,i.state_entry_version,i.workflow_id,i.workflow_state,s.revision,p.revision)
           AND EXISTS(SELECT 1 FROM json_each(r.pairs) rp
                    JOIN json_each(?4) free ON (free.value->>'model',free.value->>'effort')=(rp.value->>'model',rp.value->>'effort'))
           AND NOT EXISTS(SELECT 1 FROM json_each(?5) cover
                    JOIN json_each(r.pairs) rp ON (cover.value->>'model',cover.value->>'effort')=(rp.value->>'model',rp.value->>'effort')
                    WHERE (?6=0 OR cover.value->>'paced')
                      AND (cover.value->>'user' IS NULL OR EXISTS(SELECT 1 FROM issue_runner_opt_ins c
                                  WHERE (c.issue_id,c.user_id)=(i.id,cover.value->>'user'))))
         ORDER BY {ordering} LIMIT 1",ready_predicate()
    )
}

struct Picker<'a> {
    db: &'a Connection,
    generation: Uuid,
    connections: &'a BTreeMap<Uuid, RunnerConnection>,
    now: Now,
    user: Option<String>,
}

impl Picker<'_> {
    fn in_scope(&self, scope: &Scope<'_>, free: &[ModelEffort<'_>]) -> Result<Option<RankedOffer>> {
        let cover = live_cover(self.db, scope, self.connections, self.now)?;
        let free = serde_json::to_string(free)?;
        let covers = serde_json::to_string(&cover)?;
        let sql = candidate_query(self.user.is_some());
        let mut stmt = self.db.prepare_cached(&sql)?;
        // First exclude all coverage, then only actively paced coverage. The second
        // seek is useful only when a run can cover something without delaying it.
        for covered in [false, true] {
            if covered && !cover.iter().any(|c| !c.paced) {
                break;
            }
            let mut args: Vec<&dyn rusqlite::ToSql> = vec![
                &scope.project,
                &scope.workflow,
                &scope.state,
                &free,
                &covers,
                &covered,
            ];
            if let Some(user) = &self.user {
                args.push(user);
            }
            let found = stmt
                .query_row(rusqlite::params_from_iter(args), |row| {
                    Ok(RankedOffer {
                        rank: Rank {
                            covered,
                            waiting_since: row.get(0)?,
                            issue: row.get(1)?,
                        },
                        available: Availability {
                            instance_id: None,
                            generation: self.generation,
                            project_id: scope.project.into(),
                            workflow: scope.workflow.into(),
                            state: scope.state.into(),
                        },
                        pairs: row.get(2)?,
                    })
                })
                .optional()?;
            if found.is_some() {
                return Ok(found);
            }
        }
        Ok(None)
    }
}

pub(super) fn routed_scope_query(same_workflow: bool) -> String {
    // A row-value comparison would seek to the current workflow, then scan
    // the rest of the prior state's routes. Use scalar ranges on the index.
    let range = if same_workflow {
        "r.workflow_id=?2 AND r.state_id>?3"
    } else {
        "r.workflow_id>?2"
    };
    format!(
        "SELECT r.workflow_id,r.state_id
         FROM routing_policy p
         CROSS JOIN agent_routes r INDEXED BY agent_routes_launch_scopes
         CROSS JOIN active_workflow_heads h ON (h.id,h.revision)=(r.workflow_id,r.workflow_revision)
         CROSS JOIN workflow_states s ON (s.revision,s.id)=(h.revision,r.state_id)
         WHERE p.singleton=1 AND p.source IS NOT NULL AND r.outcome='agent'
           AND (r.project_id,r.policy_revision)=(?1,p.revision) AND s.kind='active'
           AND {range}
         ORDER BY r.workflow_id,r.state_id LIMIT 1"
    )
}

pub(super) fn best(
    db: &Connection,
    runner: Uuid,
    generation: Uuid,
    conn: &RunnerConnection,
    connections: &BTreeMap<Uuid, RunnerConnection>,
    (charges, backoffs): (
        &[shunt::runner_declaration::Charge<'_>],
        &profile_backoff::ProfileBackoffs,
    ),
    now: Now,
) -> Result<Option<RankedOffer>> {
    let declaration = conn.declaration().ok_or(Error::CapabilityUnavailable)?;
    let picker = Picker {
        db,
        generation,
        connections,
        now,
        user: execution_access::runner_consent_user(db, runner)?,
    };
    let mut best: Option<RankedOffer> = None;
    let cutoff = activity::high_water(db)?;
    for project in runner_projects(db, declaration)? {
        let free = available_pairs(conn, &project, charges, |profile| {
            backoffs.available(runner, profile, charges, now.backoff)
        });
        if free.is_empty() || project_pause::paused(db, &project)? {
            continue;
        }
        // Seek by scope, not by issue. Neither seek touches other projects
        // or the remaining rows in an already visited scope.
        let mut states = db.prepare_cached(&routed_scope_query(true))?;
        let mut workflows = db.prepare_cached(&routed_scope_query(false))?;
        let read_scope =
            |r: &rusqlite::Row<'_>| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?));
        let (mut workflow, mut state) = (String::new(), String::new());
        loop {
            let next_state = if state.is_empty() {
                None
            } else {
                states
                    .query_row(params![project, workflow, state], read_scope)
                    .optional()?
            };
            let next = match next_state {
                Some(next) => Some(next),
                None => workflows
                    .query_row(params![project, workflow], read_scope)
                    .optional()?,
            };
            let Some(next) = next else { break };
            (workflow, state) = next;
            if !permits_agent(declaration, &project, &workflow, &state) {
                continue;
            }
            let scope = Scope {
                project: &project,
                workflow: &workflow,
                state: &state,
            };
            if let Some(offer) = picker.in_scope(&scope, &free)?
                && best.as_ref().is_none_or(|b| offer.rank < b.rank)
                && agents::repository_selection_valid(db, &project, &state, cutoff)?
            {
                best = Some(offer);
            }
        }
    }
    Ok(best)
}
