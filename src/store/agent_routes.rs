//! Current destination projection for ready issues.
//!
//! Policy writers must use revisions that are never reused, including after
//! removal. Authoritative mutations that withdraw a published membership
//! record the exit in the same transaction via `withdraw`.
use rusqlite::{OptionalExtension, Result, Row, Transaction, params};
use serde_json::{Value, json};
use shunt::claim_lifecycle::IssueStatus;
use shunt_policy::{Choice, Destination, DestinationError, evaluate_destination};
use uuid::Uuid;

#[derive(serde::Deserialize, serde::Serialize, ts_rs::TS)]
#[serde(deny_unknown_fields)]
pub(crate) struct RoutePair {
    model: String,
    effort: String,
}

impl From<Choice> for RoutePair {
    fn from(Choice { model, effort }: Choice) -> Self {
        Self { model, effort }
    }
}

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

fn routing_epoch(tx: &Transaction<'_>) -> Result<String> {
    tx.query_row(
        "SELECT routing_epoch FROM restore_control WHERE singleton=1",
        [],
        |row| row.get(0),
    )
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

#[derive(Debug, PartialEq, Eq, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Hold {
    MissingPolicy,
    Pending,
    Undefined,
    Conflicting,
    Invalid,
    EvaluationFailed,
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
    restore_epoch: String,
    source: String,
    input: Vec<u8>,
}

pub(crate) struct Evaluated {
    issue: Uuid,
    observed: Observation,
    restore_epoch: String,
    outcome: Outcome,
}

impl Evaluated {
    pub(crate) fn is_agent(&self) -> bool {
        matches!(
            self.outcome,
            Outcome::Destination(Destination::Agent { .. })
        )
    }

    pub(crate) fn issue(&self) -> Uuid {
        self.issue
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
        restore_epoch: routing_epoch(tx)?,
        source,
        input: input.to_string().into_bytes(),
    }))
}

impl Evaluation {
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
            restore_epoch: self.restore_epoch,
            outcome,
        })
    }
}

struct Stored {
    observed: Observation,
    decision: Uuid,
    outcome: Outcome,
}

pub(crate) fn decode_pairs(raw: &str) -> std::result::Result<Vec<Choice>, String> {
    let stored: Vec<RoutePair> = serde_json::from_str(raw).map_err(|err| err.to_string())?;
    if stored.is_empty() {
        return Err("empty routed agent pairs".into());
    }
    let mut pairs = Vec::with_capacity(stored.len());
    for entry in stored {
        if entry.model.trim().is_empty() || entry.effort.trim().is_empty() {
            return Err("blank routed agent pair".into());
        }
        let choice = Choice {
            model: entry.model,
            effort: entry.effort,
        };
        if pairs.contains(&choice) {
            return Err("duplicate routed agent pair".into());
        }
        pairs.push(choice);
    }
    Ok(pairs)
}

#[allow(dead_code)]
pub(crate) fn verify(db: &rusqlite::Connection) -> anyhow::Result<()> {
    let mut scan = db.prepare("SELECT pairs FROM agent_routes WHERE outcome='agent'")?;
    let mut rows = scan.query([])?;
    while let Some(row) = rows.next()? {
        let raw: String = row.get(0)?;
        decode_pairs(&raw)
            .map_err(|reason| anyhow::anyhow!("invalid routed agent pairs: {reason}"))?;
    }
    Ok(())
}

fn stored(tx: &Transaction<'_>, issue: Uuid) -> Result<Option<Stored>> {
    tx.query_row(
        "SELECT issue_version,state_entry_version,project_id,workflow_id,state_id,workflow_revision,
                policy_revision,decision_id,outcome,target,pairs
         FROM agent_routes WHERE issue_id=?",
        [issue.to_string()],
        |row| {
            let decision = row
                .get::<_, String>(7)?
                .parse()
                .map_err(|_| rusqlite::Error::InvalidQuery)?;
            let kind: String = row.get(8)?;
            let outcome = match kind.as_str() {
                "agent" => {
                    let raw: String = row.get(10)?;
                    let pairs = decode_pairs(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
                    Outcome::Destination(Destination::Agent { pairs })
                }
                "external_actor" => Outcome::Destination(Destination::ExternalActor {
                    actor: row.get(9)?,
                }),
                "user" => Outcome::Destination(Destination::User {
                    user_id: row.get(9)?,
                }),
                "any_user" => Outcome::Destination(Destination::AnyUser),
                "any_actor" => Outcome::Destination(Destination::AnyActor),
                "undefined" => Outcome::Held(Hold::Undefined),
                "conflicting" => Outcome::Held(Hold::Conflicting),
                "invalid" => Outcome::Held(Hold::Invalid),
                "evaluation_failed" => Outcome::Held(Hold::EvaluationFailed),
                _ => return Err(rusqlite::Error::InvalidQuery),
            };
            Ok(Stored {
                observed: observation(row)?,
                decision,
                outcome,
            })
        },
    )
    .optional()
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Membership {
    pub(crate) project: String,
    pub(crate) state: String,
    pub(crate) destination: Destination,
}

impl Stored {
    fn membership(self) -> Option<Membership> {
        match self.outcome {
            Outcome::Destination(destination) => Some(Membership {
                project: self.observed.project_id,
                state: self.observed.state_id,
                destination,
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
        restore_epoch,
        outcome,
    } = evaluated;
    if status != IssueStatus::Ready
        || restore_epoch != routing_epoch(tx)?
        || !current(tx, issue, project)?.is_some_and(|now| now == observed)
    {
        return Ok(Published::Stale);
    }

    let previous = stored(tx, issue)?;
    if previous
        .as_ref()
        .is_some_and(|row| row.observed == observed && row.outcome == outcome)
    {
        return Ok(Published::Current(None));
    }

    let (kind, target, pairs) = match &outcome {
        Outcome::Destination(Destination::Agent { pairs }) => {
            let stored: Vec<RoutePair> = pairs
                .iter()
                .map(|pair| RoutePair {
                    model: pair.model.clone(),
                    effort: pair.effort.clone(),
                })
                .collect();
            (
                "agent",
                None,
                Some(serde_json::to_string(&stored).map_err(|_| rusqlite::Error::InvalidQuery)?),
            )
        }
        Outcome::Destination(Destination::ExternalActor { actor }) => {
            ("external_actor", Some(actor), None)
        }
        Outcome::Destination(Destination::User { user_id }) => ("user", Some(user_id), None),
        Outcome::Destination(Destination::AnyUser) => ("any_user", None, None),
        Outcome::Destination(Destination::AnyActor) => ("any_actor", None, None),
        Outcome::Held(Hold::Undefined) => ("undefined", None, None),
        Outcome::Held(Hold::Conflicting) => ("conflicting", None, None),
        Outcome::Held(Hold::Invalid) => ("invalid", None, None),
        Outcome::Held(Hold::EvaluationFailed) => ("evaluation_failed", None, None),
        Outcome::Held(Hold::MissingPolicy | Hold::Pending) => {
            return Err(rusqlite::Error::InvalidQuery);
        }
    };
    let decision = Uuid::new_v4();
    tx.execute(
        "INSERT INTO agent_routes(
             issue_id,issue_version,state_entry_version,project_id,workflow_id,state_id,
             workflow_revision,policy_revision,decision_id,outcome,target,pairs
         ) VALUES (?,?,?,?,?,?,?,?,?,?,?,?)
         ON CONFLICT(issue_id) DO UPDATE SET
             issue_version=excluded.issue_version,state_entry_version=excluded.state_entry_version,
             project_id=excluded.project_id,workflow_id=excluded.workflow_id,state_id=excluded.state_id,
             workflow_revision=excluded.workflow_revision,policy_revision=excluded.policy_revision,
             decision_id=excluded.decision_id,outcome=excluded.outcome,target=excluded.target,
             pairs=excluded.pairs",
        params![
            issue.to_string(),
            observed.issue_version,
            observed.state_entry_version,
            observed.project_id,
            observed.workflow_id,
            observed.state_id,
            observed.workflow_revision,
            observed.policy_revision,
            decision.to_string(),
            kind,
            target,
            pairs,
        ],
    )?;
    let next = Stored {
        observed,
        decision,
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
    match route.outcome {
        Outcome::Destination(destination) => Ok(RouteView::Routed {
            decision: route.decision,
            destination,
        }),
        Outcome::Held(reason) => Ok(RouteView::Held(reason)),
    }
}
