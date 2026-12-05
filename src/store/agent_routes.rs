//! Current destination projection for ready issues.
//!
//! Policy writers must use revisions that are never reused, including after
//! removal. Authoritative mutations that withdraw a published membership
//! record the exit in the same transaction via `withdraw`.
use rusqlite::{OptionalExtension, Result, Row, Transaction, params};
use serde_json::{Value, json};
use shunt::claim_lifecycle::IssueStatus;
use shunt_policy::{Destination, DestinationError, evaluate_destination};
use uuid::Uuid;

#[derive(Debug, PartialEq, Eq)]
struct Observation {
    issue_version: i64,
    state_entry_version: i64,
    project_id: String,
    workflow_id: String,
    state_id: String,
    workflow_revision: i64,
    policy_revision: i64,
}

fn observation(row: &Row<'_>) -> Result<Observation> {
    Ok(Observation {
        issue_version: row.get(0)?,
        state_entry_version: row.get(1)?,
        project_id: row.get(2)?,
        workflow_id: row.get(3)?,
        state_id: row.get(4)?,
        workflow_revision: row.get(5)?,
        policy_revision: row.get(6)?,
    })
}

/// The caller resolves the project and effective issue status in this transaction.
fn current(tx: &Transaction<'_>, issue: Uuid, project: &str) -> Result<Option<Observation>> {
    tx.query_row(
        "SELECT i.version,i.state_entry_version,i.project_id,i.workflow_id,i.workflow_state,
                h.revision,p.revision
         FROM issues i JOIN workflow_heads h ON h.id=i.workflow_id
         JOIN routing_policy p ON p.singleton=1
         WHERE i.id=?1 AND i.project_id=?2 AND i.state_entry_version IS NOT NULL AND p.source IS NOT NULL",
        params![issue.to_string(), project],
        observation,
    )
    .optional()
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Hold {
    MissingPolicy,
    Pending,
    Undefined,
    Conflicting,
    Invalid,
    EvaluationFailed,
    ActorPickupUnsupported,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RouteView {
    Ineligible,
    Held(Hold),
    Routed {
        decision: Uuid,
        destination: Destination,
    },
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Destination(Destination),
    Held(Hold),
}

pub(crate) struct Evaluation {
    issue: Uuid,
    observed: Observation,
    grant_id: Option<Uuid>,
    source: String,
    input: Vec<u8>,
}

pub(crate) struct Evaluated {
    issue: Uuid,
    observed: Observation,
    grant_id: Option<Uuid>,
    outcome: Outcome,
}

impl Evaluated {
    pub(crate) fn issue(&self) -> Uuid {
        self.issue
    }

    pub(crate) fn qualify_actor(
        mut self,
        configured_project: &str,
        actor_name: &str,
        grant_id: Option<Uuid>,
    ) -> Option<Self> {
        if self.observed.project_id != configured_project {
            match &self.outcome {
                Outcome::Destination(Destination::ExternalActor { actor })
                    if actor == actor_name =>
                {
                    if self.grant_id != grant_id {
                        return None;
                    }
                    if grant_id.is_some() {
                        return Some(self);
                    }
                    self.outcome = Outcome::Held(Hold::ActorPickupUnsupported);
                }
                Outcome::Destination(Destination::ExternalActor { .. } | Destination::AnyActor) => {
                    self.outcome = Outcome::Held(Hold::ActorPickupUnsupported);
                }
                _ => (),
            }
        }
        self.grant_id = None;
        Some(self)
    }
}

/// Labels and metadata come from the same issue snapshot. Their writers must
/// advance the issue version. The caller evaluates the returned work outside SQLite.
pub(crate) fn observe(
    tx: &Transaction<'_>,
    issue: Uuid,
    project: &str,
    status: IssueStatus,
    labels: &[String],
    metadata: &Value,
) -> Result<Option<Evaluation>> {
    if status != IssueStatus::Ready {
        return Ok(None);
    }
    let Some(observed) = current(tx, issue, project)? else {
        return Ok(None);
    };
    let (source, task): (String, String) = tx.query_row(
        "SELECT p.source,i.task FROM routing_policy p, issues i
         WHERE p.singleton=1 AND i.id=?",
        [issue.to_string()],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let input = json!({
        "project": {"id": observed.project_id},
        "workflow": {"id": observed.workflow_id},
        "state": {"id": observed.state_id},
        "issue": {"id": issue, "task": task, "labels": labels, "metadata": metadata}
    });
    Ok(Some(Evaluation {
        issue,
        observed,
        grant_id: None,
        source,
        input: input.to_string().into_bytes(),
    }))
}

impl Evaluation {
    pub(crate) fn with_grant(mut self, grant_id: Option<Uuid>) -> Self {
        self.grant_id = grant_id;
        self
    }

    /// Busy leaves the existing projection alone. The caller can reschedule.
    pub(crate) fn evaluate(self) -> Option<Evaluated> {
        let outcome = match evaluate_destination(&self.source, &self.input) {
            Ok(destination) => Outcome::Destination(destination),
            Err(DestinationError::Undefined) => Outcome::Held(Hold::Undefined),
            Err(DestinationError::Conflicting) => Outcome::Held(Hold::Conflicting),
            Err(DestinationError::Invalid) => Outcome::Held(Hold::Invalid),
            Err(DestinationError::EvaluationFailed) => Outcome::Held(Hold::EvaluationFailed),
            Err(DestinationError::Busy) => return None,
        };
        Some(Evaluated {
            issue: self.issue,
            observed: self.observed,
            grant_id: self.grant_id,
            outcome,
        })
    }
}

struct Stored {
    observed: Observation,
    decision: Uuid,
    grant_id: Option<Uuid>,
    outcome: Outcome,
}

fn stored(tx: &Transaction<'_>, issue: Uuid) -> Result<Option<Stored>> {
    tx.query_row(
        "SELECT issue_version,state_entry_version,project_id,workflow_id,state_id,workflow_revision,
                policy_revision,decision_id,outcome,target,grant_id
         FROM agent_routes WHERE issue_id=?",
        [issue.to_string()],
        |row| {
            let decision = row.get::<_, String>(7)?.parse().map_err(|_| rusqlite::Error::InvalidQuery)?;
            let kind: String = row.get(8)?;
            let outcome = match kind.as_str() {
                "agent" => Outcome::Destination(Destination::Agent),
                "external_actor" => Outcome::Destination(Destination::ExternalActor { actor: row.get(9)? }),
                "user" => Outcome::Destination(Destination::User { user_id: row.get(9)? }),
                "any_user" => Outcome::Destination(Destination::AnyUser),
                "any_actor" => Outcome::Destination(Destination::AnyActor),
                "undefined" => Outcome::Held(Hold::Undefined),
                "conflicting" => Outcome::Held(Hold::Conflicting),
                "invalid" => Outcome::Held(Hold::Invalid),
                "evaluation_failed" => Outcome::Held(Hold::EvaluationFailed),
                "actor_pickup_unsupported" => Outcome::Held(Hold::ActorPickupUnsupported),
                _ => return Err(rusqlite::Error::InvalidQuery),
            };
            Ok(Stored { observed: observation(row)?, decision, outcome, grant_id: row.get::<_, Option<String>>(10)?
                .map(|id| id.parse().map_err(|_| rusqlite::Error::InvalidQuery)).transpose()? })
        },
    )
    .optional()
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Membership {
    pub(crate) project: String,
    pub(crate) state: String,
    pub(crate) destination: Destination,
    pub(crate) grant_id: Option<Uuid>,
}

impl Stored {
    fn membership(self) -> Option<Membership> {
        match self.outcome {
            Outcome::Destination(destination) => Some(Membership {
                project: self.observed.project_id,
                state: self.observed.state_id,
                destination,
                grant_id: self.grant_id,
            }),
            Outcome::Held(_) => None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct MembershipChange {
    pub(crate) before: Option<Membership>,
    pub(crate) after: Option<Membership>,
}

fn change(before: Option<Membership>, after: Option<Membership>) -> Option<MembershipChange> {
    (before != after).then_some(MembershipChange { before, after })
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Published {
    Stale,
    Current(Option<Box<MembershipChange>>),
}

/// The caller appends any returned membership change in this transaction.
/// Repeat publication of the same observation and result preserves its decision ID.
pub(crate) fn publish(
    tx: &Transaction<'_>,
    project: &str,
    status: IssueStatus,
    evaluated: Evaluated,
) -> Result<Published> {
    let Evaluated {
        issue,
        observed,
        grant_id,
        outcome,
    } = evaluated;
    if status != IssueStatus::Ready
        || !current(tx, issue, project)?.is_some_and(|now| now == observed)
    {
        return Ok(Published::Stale);
    }

    let previous = stored(tx, issue)?;
    if previous.as_ref().is_some_and(|row| {
        row.observed == observed && row.outcome == outcome && row.grant_id == grant_id
    }) {
        return Ok(Published::Current(None));
    }

    let (kind, target) = match &outcome {
        Outcome::Destination(Destination::Agent) => ("agent", None),
        Outcome::Destination(Destination::ExternalActor { actor }) => {
            ("external_actor", Some(actor))
        }
        Outcome::Destination(Destination::User { user_id }) => ("user", Some(user_id)),
        Outcome::Destination(Destination::AnyUser) => ("any_user", None),
        Outcome::Destination(Destination::AnyActor) => ("any_actor", None),
        Outcome::Held(Hold::Undefined) => ("undefined", None),
        Outcome::Held(Hold::Conflicting) => ("conflicting", None),
        Outcome::Held(Hold::Invalid) => ("invalid", None),
        Outcome::Held(Hold::EvaluationFailed) => ("evaluation_failed", None),
        Outcome::Held(Hold::ActorPickupUnsupported) => ("actor_pickup_unsupported", None),
        Outcome::Held(Hold::MissingPolicy | Hold::Pending) => {
            return Err(rusqlite::Error::InvalidQuery);
        }
    };
    let decision = Uuid::new_v4();
    tx.execute(
        "INSERT INTO agent_routes VALUES (?,?,?,?,?,?,?,?,?,?,?,?)
         ON CONFLICT(issue_id) DO UPDATE SET
             issue_version=excluded.issue_version,state_entry_version=excluded.state_entry_version,
             project_id=excluded.project_id,workflow_id=excluded.workflow_id,state_id=excluded.state_id,
             workflow_revision=excluded.workflow_revision,policy_revision=excluded.policy_revision,
             decision_id=excluded.decision_id,outcome=excluded.outcome,target=excluded.target,
             grant_id=excluded.grant_id",
        params![
            issue.to_string(), observed.issue_version, observed.state_entry_version, observed.project_id,
            observed.workflow_id, observed.state_id, observed.workflow_revision, observed.policy_revision,
            decision.to_string(), kind, target, grant_id.map(|id| id.to_string()),
        ],
    )?;
    let next = Stored {
        observed,
        decision,
        grant_id,
        outcome,
    };
    Ok(Published::Current(
        change(previous.and_then(Stored::membership), next.membership()).map(Box::new),
    ))
}

/// Withdraw the published membership when a mutation makes the route unavailable.
/// Call within that mutation and record any returned exit in the instance activity.
pub(crate) fn withdraw(tx: &Transaction<'_>, issue: Uuid) -> Result<Option<MembershipChange>> {
    let before = stored(tx, issue)?.and_then(Stored::membership);
    tx.execute(
        "DELETE FROM agent_routes WHERE issue_id=?",
        [issue.to_string()],
    )?;
    Ok(change(before, None))
}

pub(crate) fn inspect(
    tx: &Transaction<'_>,
    issue: Uuid,
    project: &str,
    status: IssueStatus,
) -> Result<RouteView> {
    if status != IssueStatus::Ready {
        return Ok(RouteView::Ineligible);
    }
    let Some(current) = current(tx, issue, project)? else {
        return Ok(RouteView::Held(Hold::MissingPolicy));
    };
    let Some(route) = stored(tx, issue)?.filter(|row| row.observed == current) else {
        return Ok(RouteView::Held(Hold::Pending));
    };
    if route.grant_id.is_some()
        && !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM current_qualified_route_grants WHERE issue_id=?)",
            [issue.to_string()],
            |row| row.get::<_, bool>(0),
        )?
    {
        return Ok(RouteView::Held(Hold::Pending));
    }
    match route.outcome {
        Outcome::Destination(destination) => Ok(RouteView::Routed {
            decision: route.decision,
            destination,
        }),
        Outcome::Held(reason) => Ok(RouteView::Held(reason)),
    }
}

/// Call in the pickup or action transaction, then check destination and authority.
pub(crate) fn check(
    tx: &Transaction<'_>,
    issue: Uuid,
    project: &str,
    status: IssueStatus,
    observed: Uuid,
) -> Result<Option<Destination>> {
    match inspect(tx, issue, project, status)? {
        RouteView::Routed {
            decision,
            destination,
        } if decision == observed => Ok(Some(destination)),
        _ => Ok(None),
    }
}
