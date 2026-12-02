//! One instance policy and one authenticated, single-slot runner.
use super::*;
use shunt::routing::{self, ModelEffort, RunnerCapacity, Selection};
use shunt_policy::Choice;
use std::collections::BTreeSet;

pub const DEFAULT_SOURCE: &str = include_str!("../default-policy.rego");

#[derive(Debug, PartialEq, Eq)]
pub struct Work {
    number: i64,
    issue: String,
    task: String,
    version: i64,
    entry: i64,
    policy: Policy,
    capacity: Capacity,
}

// A connected stream advertises the fixed tracer pair. A second stream for the
// same runner never adds a slot. Recovery and unverified stops reserve the slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Capacity {
    Offline = -1,
    Reserved = 0,
    Free = 1,
}

impl Capacity {
    fn read(db: &Connection, streams: usize) -> Result<Self> {
        if streams == 0 {
            return Ok(Self::Offline);
        }
        let reserved = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE runner=? AND
              ((finish IS NULL AND recovery IS NULL) OR stop_pending=1 OR retry_after IS NOT NULL))",
            [RUNNER_ID], |r| r.get::<_, bool>(0),
        )?;
        Ok(if reserved { Self::Reserved } else { Self::Free })
    }

    fn slots(self) -> usize {
        usize::from(self == Self::Free)
    }
}

pub enum Outcome {
    Choices(BTreeSet<Choice>),
    Invalid,
    Busy,
}

impl Work {
    pub fn evaluate(&self) -> Outcome {
        let runners = if self.capacity == Capacity::Offline {
            vec![]
        } else {
            vec![json!({
                "id": RUNNER_ID,
                "total_slots": 1,
                "free_slots": self.capacity.slots(),
                "capabilities": [{"model": FIXED_CHOICE.model, "effort": FIXED_CHOICE.effort}],
            })]
        };
        let snapshot = json!({
            "issue": {
                "id": self.issue,
                "number": self.number,
                "task": self.task,
                "version": self.version,
                "workflow_state": WorkflowStateId::IMPLEMENT,
                "state_entry_version": self.entry,
                "workflow_revision": WORKFLOW_REVISION,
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

pub enum Applied {
    Assigned,
    Held,
    Stale,
    Busy,
}

fn policy(db: &Connection) -> Result<Policy> {
    Ok(db.query_row(
        "SELECT revision,source FROM routing_policy WHERE singleton=1",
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
// capacity change can make an earlier issue eligible while the guest runs.
fn next(db: &Connection, streams: usize) -> Result<Option<Work>> {
    let policy = policy(db)?;
    let revision = policy.revision;
    let capacity = Capacity::read(db, streams)?;
    Ok(db
        .query_row(
            "SELECT number,id,task,version,state_entry_version FROM issues i
         WHERE workflow_state=? AND i.duplicate_of IS NULL
         AND NOT EXISTS(SELECT 1 FROM direct_blockers b WHERE b.dependent=i.id AND NOT b.complete)
         AND NOT EXISTS(SELECT 1 FROM runs r WHERE r.issue_id=i.id
                        AND COALESCE(r.recovery,'') NOT IN ('launch_timeout','blocked_before_start','duplicate_before_start'))
         AND NOT EXISTS(SELECT 1 FROM routing_holds h WHERE h.issue=i.id AND h.version=i.version
                        AND h.revision=? AND h.capacity=?)
         ORDER BY number LIMIT 1",
            params![
                WorkflowStateId::IMPLEMENT.as_str(),
                revision,
                capacity as i64
            ],
            |r| {
                Ok(Work {
                    number: r.get(0)?,
                    issue: r.get(1)?,
                    task: r.get(2)?,
                    version: r.get(3)?,
                    entry: r.get(4)?,
                    policy,
                    capacity,
                })
            },
        )
        .optional()?)
}

pub struct ValidatedPolicy(ReplacePolicy);

impl ValidatedPolicy {
    pub fn new(req: ReplacePolicy) -> anyhow::Result<Self> {
        shunt_policy::validate_v1(&req.source)?;
        Ok(Self(req))
    }
}

impl Store {
    pub fn policy(&self, user: &str) -> Result<Policy> {
        if !self.keys.user(user) {
            return Err(Error::Unauthorized);
        }
        policy(&self.db)
    }

    // Called only after validation outside the store. Verify authority and
    // the observed revision again when publishing the new source.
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

    pub fn stream_opened(&mut self) -> bool {
        self.streams += 1;
        self.streams == 1
    }

    pub fn stream_closed(&mut self) -> bool {
        self.streams -= 1;
        self.streams == 0
    }

    pub fn next_work(&mut self) -> Result<Option<Work>> {
        if self.repository.is_err() {
            return Ok(None);
        }
        self.sweep_at((self.clock)())?;
        let tx = self.db.transaction()?;
        next(&tx, self.streams)
    }

    pub fn apply(&mut self, work: Work, result: Outcome) -> Result<Applied> {
        if matches!(result, Outcome::Busy) {
            return Ok(Applied::Busy);
        }
        let now = (self.clock)();
        self.sweep_at(now)?;
        let tx = self.db.transaction()?;
        if next(&tx, self.streams)?.as_ref() != Some(&work) {
            return Ok(Applied::Stale);
        }
        let runner = RunnerCapacity {
            runner_id: RUNNER_ID,
            free_slots: work.capacity.slots(),
            capabilities: &[FIXED_CHOICE],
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
                let Ok(repository) = &self.repository else {
                    return Ok(Applied::Stale);
                };
                let id = Uuid::new_v4().to_string();
                let launch = Launch {
                    issue_id: parse_id(&work.issue)?,
                    task: work.task,
                    repository: repository.clone(),
                    workflow_state: WorkflowStateId::IMPLEMENT,
                    state_entry_version: work.entry,
                    workflow_revision: WORKFLOW_REVISION,
                    policy_revision: Some(work.policy.revision),
                    guidance: self.guidance.clone(),
                    model: choice.model.into(),
                    effort: choice.effort.into(),
                };
                tx.execute(
                    "INSERT INTO runs(id,issue_id,runner,seed_id,launch,assignment_deadline)
                            VALUES (?,?,?,?,?,?)",
                    params![
                        id,
                        work.issue,
                        runner_id,
                        self.keys.fingerprint(),
                        serde_json::to_string(&launch)?,
                        now + recovery::GRACE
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
        tx.execute("INSERT INTO routing_holds VALUES(?,?,?,?,?)
                    ON CONFLICT(issue) DO UPDATE SET version=excluded.version, revision=excluded.revision,
                    capacity=excluded.capacity, reason=excluded.reason",
                   params![work.issue,work.version,work.policy.revision,work.capacity as i64,reason])?;
        tx.commit()?;
        Ok(Applied::Held)
    }

    pub(super) fn routing_hold(&self, issue: &str) -> Result<Option<String>> {
        Ok(self
            .db
            .query_row(
                "SELECT h.reason FROM routing_holds h
              JOIN issues i ON i.id=h.issue AND i.version=h.version
              JOIN routing_policy p ON p.revision=h.revision
              WHERE h.issue=? AND h.capacity=?",
                params![issue, Capacity::read(&self.db, self.streams)? as i64],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn delivery(&mut self, runner: &str) -> Result<Option<Assignment>> {
        self.runner(runner)?;
        self.sweep_at((self.clock)())?;
        let row = self
            .db
            .query_row(
                "SELECT id,launch FROM runs WHERE runner=? AND execution_id IS NULL
                              AND finish IS NULL AND recovery IS NULL",
                [RUNNER_ID],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        row.map(|(id, launch)| {
            let run_id = parse_id(&id)?;
            let launch: Launch = serde_json::from_str(&launch)?;
            Ok(Assignment {
                run_id,
                run_key: self.keys.issue(run_id),
                model: launch.model,
                effort: launch.effort,
            })
        })
        .transpose()
    }
}
