//! One instance policy and authenticated runner connections.
use super::*;
use shunt::routing::ModelEffort;
#[cfg(test)]
use shunt::routing::{self, RunnerCapacity, Selection};
use shunt::runner_declaration::{Charge, Declaration, Rejected, ReservationState};
#[cfg(test)]
use shunt_policy::Choice;
#[cfg(test)]
use std::collections::BTreeSet;

#[cfg(test)]
pub const DEFAULT_SOURCE: &str = include_str!("../default-policy.rego");

#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
pub struct Work {
    number: i64,
    issue: String,
    task: String,
    version: i64,
    entry: i64,
    state: WorkflowStateId,
    workflow_revision: u32,
    workflow_id: String,
    policy: Policy,
    capacity: Capacity,
}

#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
struct Capacity {
    connection: RunnerConnection,
    reserved: bool,
}

#[cfg(test)]
impl Capacity {
    fn read(db: &Connection, connection: &RunnerConnection) -> Result<Self> {
        let reserved = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE runner=? AND
              ((finish IS NULL AND recovery IS NULL) OR stop_pending=1 OR retry_after IS NOT NULL))",
            [RUNNER_ID], |r| r.get(0),
        )?;
        Ok(Self {
            connection: connection.clone(),
            reserved,
        })
    }

    fn slots(&self) -> usize {
        self.connection
            .declaration()
            .filter(|_| !self.reserved)
            .map_or(0, |d| usize::from(d.total_slots()))
    }

    fn available_pairs(&self) -> Vec<ModelEffort<'_>> {
        if self.slots() == 0 {
            return Vec::new();
        }
        self.connection
            .declaration()
            .into_iter()
            .flat_map(Declaration::capabilities)
            .filter(|pair| self.connection.claim_group(*pair, &[]).is_some())
            .collect()
    }

    fn stamp(&self) -> String {
        match self.connection.revision() {
            Some((generation, sequence)) => format!("{generation}/{sequence}/{}", self.slots()),
            None => "offline".into(),
        }
    }
}

// Pending runs and runs without verified stops both consume capacity.
pub(crate) struct Reservation {
    id: String,
    group: String,
    model: String,
    effort: String,
    state: ReservationState,
}

impl Reservation {
    pub(super) fn read(db: &Connection, runner: Uuid) -> Result<Vec<Self>> {
        Self::read_from(
            db,
            runner,
            if crate::deployment::attached(db)? {
                Some("registry")
            } else {
                None
            },
        )
    }

    pub(crate) fn read_registry(db: &Connection, runner: Uuid) -> Result<Vec<Self>> {
        Self::read_from(db, runner, Some("main"))
    }

    fn read_from(db: &Connection, runner: Uuid, registry: Option<&str>) -> Result<Vec<Self>> {
        let query = if let Some(registry) = registry {
            format!(
                "SELECT run_id,group_id,model,effort,execution_id IS NOT NULL
             FROM {registry}.deployment_runner_charges WHERE runner_id=? AND charged=1
             ORDER BY run_id"
            )
        } else {
            "SELECT id, capacity_group, json_extract(launch,'$.model'), json_extract(launch,'$.effort'),
                    execution_id IS NOT NULL FROM runs
             WHERE runner=? AND ((finish IS NULL AND recovery IS NULL) OR stop_pending=1)
             ORDER BY id".into()
        };
        let mut statement = db.prepare_cached(&query)?;
        Ok(statement
            .query_map([runner.to_string()], |row| {
                let admitted: bool = row.get(4)?;
                Ok(Self {
                    id: row.get(0)?,
                    group: row.get(1)?,
                    model: row.get(2)?,
                    effort: row.get(3)?,
                    state: if admitted {
                        ReservationState::Admitted
                    } else {
                        ReservationState::Pending
                    },
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn charge(&self) -> Charge<'_> {
        Charge {
            group: &self.group,
            pair: ModelEffort {
                model: &self.model,
                effort: &self.effort,
            },
            state: self.state,
        }
    }
}

pub(super) fn pending_can_start(
    db: &Connection,
    connection: &RunnerConnection,
    runner: Uuid,
    id: &str,
) -> Result<bool> {
    let reservations = Reservation::read(db, runner)?;
    let charges: Vec<_> = reservations.iter().map(Reservation::charge).collect();
    Ok(reservations
        .iter()
        .find(|r| r.id == id)
        .is_some_and(|r| connection.can_start_pending(r.charge(), &charges)))
}

#[cfg(test)]
pub enum Delivery {
    Superseded,
    Pending(Option<Assignment>),
}

#[cfg(test)]
pub enum Outcome {
    Choices(BTreeSet<Choice>),
    Invalid,
    Busy,
}

#[cfg(test)]
impl Work {
    pub fn evaluate(&self) -> Outcome {
        let runners: Vec<_> = self
            .capacity
            .connection
            .declaration()
            .into_iter()
            .map(|d| {
                json!({
                    "id": RUNNER_ID,
                    "total_slots": d.total_slots(),
                    "free_slots": self.capacity.slots(),
                    "capabilities": d.capabilities().collect::<Vec<_>>(),
                    "available_capabilities": self.capacity.available_pairs(),
                })
            })
            .collect();
        let snapshot = json!({
            "issue": {
                "id": self.issue,
                "number": self.number,
                "task": self.task,
                "version": self.version,
                "workflow_state": self.state,
                "state_entry_version": self.entry,
                "workflow_revision": self.workflow_revision,
            },
            "runners": runners,
        });
        match shunt_policy::evaluate_v1(&self.policy.source, snapshot.to_string().as_bytes()) {
            Ok(rows) => Outcome::Choices(rows),
            Err(e) if e.is::<shunt_policy::Busy>() => Outcome::Busy,
            Err(_) => Outcome::Invalid,
        }
    }
}

#[cfg(test)]
pub enum Applied {
    Assigned,
    Held,
    Stale,
    Busy,
}

#[cfg(test)]
fn policy(db: &Connection) -> Result<Policy> {
    Ok(db.query_row(
        "SELECT revision,coalesce(source,'') FROM routing_policy WHERE singleton=1",
        [],
        |r| {
            Ok(Policy {
                revision: r.get(0)?,
                source: r.get(1)?,
            })
        },
    )?)
}

// Re-read the oldest ready issue without a current disposition at commit. A
// capacity change can make an earlier issue eligible during evaluation.
#[cfg(test)]
fn next(db: &Connection, connection: &RunnerConnection) -> Result<Option<Work>> {
    if restore::identity(db)?.is_some() {
        return Ok(None);
    }
    let policy = policy(db)?;
    let revision = policy.revision;
    let capacity = Capacity::read(db, connection)?;
    Ok(db
        .query_row(
            "SELECT i.number,i.id,i.task,i.version,i.state_entry_version,i.workflow_state,s.revision,i.workflow_id
         FROM issues i JOIN current_workflow_states s ON (s.workflow_id,s.id)=(i.workflow_id,i.workflow_state)
         WHERE s.kind='active' AND i.duplicate_of IS NULL AND i.manually_parked=0
         AND NOT EXISTS(SELECT 1 FROM direct_blockers b WHERE b.dependent=i.id AND NOT b.complete AND NOT b.withdrawn)
         AND EXISTS(SELECT 1 FROM resumable_issues ready WHERE ready.id=i.id)
         AND NOT EXISTS(SELECT 1 FROM routing_holds h WHERE h.issue=i.id AND h.version=i.version
                        AND h.revision=? AND h.capacity=? AND h.workflow_revision=s.revision)
         ORDER BY number LIMIT 1",
            params![
                revision,
                capacity.stamp()
            ],
            |r| {
                Ok(Work {
                    number: r.get(0)?,
                    issue: r.get(1)?,
                    task: r.get(2)?,
                    version: r.get(3)?,
                    entry: r.get(4)?,
                    state: WorkflowStateId::from(r.get::<_,String>(5)?),
                    workflow_revision: r.get(6)?,
                    workflow_id: r.get(7)?,
                    policy,
                    capacity,
                })
            },
        )
        .optional()?)
}

#[cfg(test)]
pub struct ValidatedPolicy(ReplacePolicy);

#[cfg(test)]
impl ValidatedPolicy {
    pub fn new(req: ReplacePolicy) -> anyhow::Result<Self> {
        shunt_policy::validate_v1(&req.source)?;
        Ok(Self(req))
    }
}

#[cfg(test)]
fn hold(tx: Transaction<'_>, work: &Work, reason: &str) -> Result<Applied> {
    tx.execute("INSERT INTO routing_holds VALUES(?,?,?,?,?,?)
                    ON CONFLICT(issue) DO UPDATE SET version=excluded.version, revision=excluded.revision,
                    workflow_revision=excluded.workflow_revision,
                    capacity=excluded.capacity, reason=excluded.reason",
                   params![work.issue,work.version,work.policy.revision,work.workflow_revision,work.capacity.stamp(),reason])?;
    tx.commit()?;
    Ok(Applied::Held)
}

impl Store {
    // Called only after validation outside the store. Verify authority and
    // the observed revision again when publishing the new source.
    #[cfg(test)]
    pub fn replace_policy(
        &mut self,
        user: &str,
        ValidatedPolicy(req): ValidatedPolicy,
    ) -> Result<Policy> {
        if !self.keys.user(user) {
            return Err(Error::Unauthorized);
        }
        let next = req
            .base_revision
            .checked_add(1)
            .ok_or(Error::Conflict("policy revision exhausted"))?;
        let n = self.db.execute(
            "UPDATE routing_policy SET revision=?, source=?
                                  WHERE singleton=1 AND revision=?",
            params![next, req.source, req.base_revision],
        )?;
        if n != 1 {
            return Err(Error::Conflict("stale policy revision"));
        }
        Ok(Policy {
            revision: next,
            source: req.source,
        })
    }

    #[cfg(test)]
    pub fn declare(&mut self, key: &str, generation: Option<Uuid>, d: Declaration) -> Result<Uuid> {
        self.declare_runner(key, generation, d)
            .map(|(_, generation)| generation)
    }

    pub fn declare_runner(
        &mut self,
        key: &str,
        generation: Option<Uuid>,
        d: Declaration,
    ) -> Result<(Uuid, Uuid)> {
        let credential = runner_registry::authenticate(&self.db, &self.keys, key)?;
        if credential.retired {
            return Err(Error::Unauthorized);
        }
        let runner = credential.runner;
        runner_registry::active_user(&self.db, runner)?;
        let report = d.backoff_seconds();
        if let Some(scopes) = d.enabled_agents() {
            let mut known = self
                .db
                .prepare_cached("SELECT EXISTS(SELECT 1 FROM projects WHERE id=?)")?;
            for scope in scopes {
                if scope.instance_id.is_some() {
                    return Err(Error::Invalid(
                        "instance-qualified runner scope requires a deployment",
                    ));
                }
                if !known.query_row([&scope.project_id], |row| row.get::<_, bool>(0))? {
                    return Err(Error::Invalid("enabled agent project is unknown"));
                }
            }
        }
        let reservations = Reservation::read(&self.db, runner)?;
        let charges: Vec<_> = reservations.iter().map(Reservation::charge).collect();
        let prior = self.connections.get(&runner);
        let mut connection = prior.cloned().unwrap_or_default();
        let generation = match generation {
            Some(g) => connection.replace(g, d, &charges).map(|()| g),
            None => connection.open(d, &charges),
        }
        .map_err(|e| match e {
            Rejected::StaleGeneration | Rejected::InvalidSequence => {
                Error::Conflict("stale runner declaration")
            }
            Rejected::ChargedGroupChanged => {
                Error::Conflict("capacity group still has a reservation")
            }
            _ => Error::Invalid("invalid runner declaration"),
        })?;
        let now = (self.clock)();
        let prior_declaration = prior.and_then(RunnerConnection::declaration);
        let current_declaration = connection.declaration().expect("accepted declaration");
        let event = match prior_declaration {
            None => Some(runner_activity::Kind::Connected),
            Some(previous) if !current_declaration.same_advertised_capabilities(previous) => {
                Some(runner_activity::Kind::CapabilitiesChanged)
            }
            Some(_) => None,
        };
        if event.is_some() || report.is_some() {
            let tx = self.db.transaction()?;
            if prior_declaration.is_none() {
                // A failed previous disconnect write must not suppress a real reopen.
                let closed_at = self
                    .pending_runner_disconnects
                    .get(&runner)
                    .map_or(now, |&(_, closed_at)| closed_at);
                runner_activity::disconnect(&tx, runner, closed_at)?;
            }
            if let Some(event) = event {
                runner_activity::record(&tx, runner, now, event)?;
            }
            if let Some(seconds) = report {
                restore::allow_work(&tx)?;
                runner_backoff::record_local(&tx, credential, now, seconds)?;
            }
            tx.commit()?;
        }
        self.pending_runner_disconnects.remove(&runner);
        Arc::make_mut(&mut self.connections).insert(runner, connection);
        Ok((runner, generation))
    }

    #[cfg(test)]
    pub(super) fn fixture_connection(&self) -> RunnerConnection {
        self.connections
            .get(&parse_id(RUNNER_ID).expect("fixture runner ID"))
            .cloned()
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub fn stream_closed(&mut self, generation: Uuid) -> bool {
        self.close_runner_stream(parse_id(RUNNER_ID).expect("fixture runner ID"), generation)
            .expect("close fixture stream")
    }

    pub fn close_runner_stream(&mut self, runner: Uuid, generation: Uuid) -> Result<bool> {
        if !self.active_runner_generation(runner, generation) {
            return Ok(false);
        }
        // Stop dispatching through a dead stream even if the disk write fails.
        Arc::make_mut(&mut self.connections).remove(&runner);
        let now = (self.clock)();
        self.pending_runner_disconnects
            .insert(runner, (generation, now));
        let tx = self.db.transaction()?;
        runner_activity::disconnect(&tx, runner, now)?;
        tx.commit()?;
        self.pending_runner_disconnects.remove(&runner);
        Ok(true)
    }
    #[cfg(test)]
    pub fn next_work(&mut self) -> Result<Option<Work>> {
        self.sweep_at((self.clock)())?;
        let connection = self.fixture_connection();
        let tx = self.db.transaction()?;
        next(&tx, &connection)
    }

    #[cfg(test)]
    pub fn apply(&mut self, work: Work, result: Outcome) -> Result<Applied> {
        if matches!(result, Outcome::Busy) {
            return Ok(Applied::Busy);
        }
        let now = (self.clock)();
        self.sweep_at(now)?;
        let connection = self.fixture_connection();
        let tx = self.db.transaction()?;
        if next(&tx, &connection)?.as_ref() != Some(&work) {
            return Ok(Applied::Stale);
        }
        let eligible = work.capacity.available_pairs();
        let runner = RunnerCapacity {
            runner_id: RUNNER_ID,
            free_slots: work.capacity.slots(),
            capabilities: &eligible,
        };
        let pairs: Vec<_> = match &result {
            Outcome::Choices(choices) => choices
                .iter()
                .map(|c| ModelEffort {
                    model: &c.model,
                    effort: &c.effort,
                })
                .collect(),
            Outcome::Invalid => vec![],
            Outcome::Busy => unreachable!(),
        };
        let reason = match routing::select(&pairs, &[runner]) {
            Selection::InvalidPolicy => "routing_error",
            Selection::Waiting => "waiting",
            Selection::Candidate { runner_id, choice } => {
                let id = Uuid::new_v4().to_string();
                let group = connection
                    .claim_group(choice, &[])
                    .ok_or(Error::Conflict("runner capability changed"))?;
                let state = &work.state;
                let Some((guidance, prompt_versions)) =
                    guidance::resolve(&tx, &self.guidance, &work.workflow_id, state)?
                else {
                    return hold(tx, &work, "guidance_too_large");
                };
                let launch = Launch {
                    guidance,
                    prompt_versions: Some(prompt_versions),
                    journal_revision: Some(guidance::journal_head(&tx, &work.workflow_id, state)?),
                    issue_id: parse_id(&work.issue)?,
                    task: work.task,
                    repository: Repository {
                        path: "/fixture".into(),
                        revision: "main".into(),
                        commit: "test".into(),
                    },
                    workflow_state: work.state,
                    state_entry_version: work.entry,
                    workflow_revision: work.workflow_revision,
                    policy_revision: Some(work.policy.revision),
                    model: choice.model.into(),
                    effort: choice.effort.into(),
                };
                tx.execute(
                    "INSERT INTO runs(id,issue_id,runner,seed_id,launch,assignment_deadline,capacity_group)
                            VALUES (?,?,?,?,?,?,?)",
                    params![
                        id,
                        work.issue,
                        runner_id,
                        self.keys.fingerprint(),
                        serde_json::to_string(&launch)?,
                        now + recovery::GRACE, group
                    ],
                )?;
                tx.execute(
                    "UPDATE recovery_clock SET observed=max(observed,?) WHERE singleton=1",
                    [now],
                )?;
                changed(&tx, "run_assigned", runner_id, &work.issue, &id)?;
                tx.execute("DELETE FROM routing_holds WHERE issue=?", [&work.issue])?;
                tx.commit()?;
                return Ok(Applied::Assigned);
            }
        };
        hold(tx, &work, reason)
    }

    #[cfg(test)]
    pub(super) fn routing_hold(&self, issue: &str) -> Result<Option<String>> {
        Ok(self
            .db
            .query_row(
                "SELECT h.reason FROM routing_holds h
              JOIN issues i ON i.id=h.issue AND i.version=h.version
              JOIN workflow_heads w ON w.id=i.workflow_id AND w.revision=h.workflow_revision
              JOIN routing_policy p ON p.revision=h.revision
              WHERE h.issue=? AND h.capacity=?",
                params![
                    issue,
                    Capacity::read(&self.db, &self.fixture_connection())?.stamp()
                ],
                |r| r.get(0),
            )
            .optional()?)
    }

    #[cfg(test)]
    pub fn delivery(&mut self, generation: Uuid) -> Result<Delivery> {
        let runner = parse_id(RUNNER_ID)?;
        if !self.active_runner_generation(runner, generation) {
            return Ok(Delivery::Superseded);
        }
        let connection = self.fixture_connection();
        self.sweep_at((self.clock)())?;
        if restore::identity(&self.db)?.is_some() {
            return Ok(Delivery::Pending(None));
        }
        let reservations = Reservation::read(&self.db, runner)?;
        let charges: Vec<_> = reservations.iter().map(Reservation::charge).collect();
        let Some(r) = reservations
            .iter()
            .find(|r| connection.can_start_pending(r.charge(), &charges))
        else {
            return Ok(Delivery::Pending(None));
        };
        let run_id = parse_id(&r.id)?;
        let (project, state, definition): (String, String, u32) = self.db.query_row(
            "SELECT i.project_id,json_extract(r.launch,'$.workflow_state'),
                    json_extract(r.launch,'$.workflow_revision')
             FROM runs r JOIN issues i ON i.id=r.issue_id WHERE r.id=?",
            [&r.id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let (project, workflow, state) =
            agents::assignment_names(&self.db, &project, &state, definition)?;
        Ok(Delivery::Pending(Some(Assignment {
            run_id,
            run_key: self.keys.issue(run_id),
            model: r.model.clone(),
            effort: r.effort.clone(),
            profile: r.group.clone(),
            project,
            workflow,
            state,
        })))
    }
}
