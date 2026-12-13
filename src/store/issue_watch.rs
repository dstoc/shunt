//! Scope a watch to one issue visible to an admitted execution.

use super::*;
use issues::AgentIssueView;

const INVALID: Error = Error::Invalid("invalid run issue watch cursor");
// Only issue changes. Consent, routing, and other runs' bookkeeping are private.
const ISSUE_CHANGES: &str = "'issue_created','issue_proposed','proposal_approved','proposal_rejected',
    'issue_edited','issue_labels_added','issue_labels_removed','issue_transitioned','issue_directly_moved',
    'comment_added','comment_edited','artifact_published','artifact_reaffirmed',
    'blocking_relations_added','blocking_relations_removed','blocker_completed','blocker_reopened',
    'blocker_resolution_changed','duplicate_changed','parent_changed','issue_manually_parked',
    'issue_manual_park_cleared','issue_retry_resumed'";

#[derive(serde::Serialize, ts_rs::TS)]
pub(crate) struct RunIssueChange {
    timestamp: i64,
    kind: String,
    issue_id: Uuid,
    issue_version: Option<i64>,
    workflow_state: Option<WorkflowStateId>,
}

pub(crate) struct Subscription {
    key: String,
    actor: (Uuid, Uuid),
    project: String,
    issue_id: Uuid,
    scope: Vec<u8>,
    pub(crate) issue: Option<AgentIssueView>,
    pub(crate) after: i64,
    pub(crate) opening: i64,
    pub(crate) opening_token: String,
}

pub(crate) struct Page {
    // The scan position never appears on the wire.
    pub(crate) scanned: i64,
    pub(crate) events: Vec<(RunIssueChange, String)>,
}

fn scope(db: &Connection, project: &str, actor: (Uuid, Uuid), issue: Uuid) -> Result<Vec<u8>> {
    let deployment: Option<(String, String)> = db
        .query_row(
            "SELECT deployment_id,file_id FROM main.deployment_instance_binding WHERE singleton=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let epoch: String = db.query_row(
        "SELECT routing_epoch FROM restore_control WHERE singleton=1",
        [],
        |row| row.get(0),
    )?;
    Ok(serde_json::to_vec(&(
        deployment, epoch, project, actor, issue,
    ))?)
}

fn seal(seed: &ring::hmac::Key, scope: &[u8], sequence: i64) -> Result<String> {
    opaque_cursor::seal(seed, scope, sequence.to_be_bytes()).ok_or(Error::InvalidActivity)
}

impl Store {
    pub(crate) fn open_run_issue_watch(
        &mut self,
        key: String,
        actor: (Uuid, Uuid),
        selected: &str,
        reference: &str,
        resume: Option<&str>,
        snapshot: bool,
    ) -> Result<Subscription> {
        let seed = self.keys.issue_watch_cursor_seed();
        let (project, issue_id, scope, issue, after, opening, opening_token) = self
            .with_run_project(&key, actor, |tx, project| {
                let issue_id =
                    issues::resolve_agent_show_reference(tx, project, selected, reference)?;
                let scope = scope(tx, project, actor, issue_id)?;
                let opening = activity::high_water(tx)?;
                let after = match resume {
                    None => opening,
                    Some("0") => 0,
                    Some(token) => i64::from_be_bytes(
                        opaque_cursor::open::<8>(&seed, &scope, token).ok_or(INVALID)?,
                    ),
                };
                if !(0..=opening).contains(&after) {
                    return Err(INVALID);
                }
                let issue = snapshot
                    .then(|| issues::read_agent_issue(tx, issue_id))
                    .transpose()?;
                let opening_token = seal(&seed, &scope, opening)?;
                Ok((
                    project.to_owned(),
                    issue_id,
                    scope,
                    issue,
                    after,
                    opening,
                    opening_token,
                ))
            })?;
        Ok(Subscription {
            key,
            actor,
            project,
            issue_id,
            scope,
            issue,
            after,
            opening,
            opening_token,
        })
    }

    fn with_live_run_issue<T>(
        &mut self,
        sub: &Subscription,
        op: impl FnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        self.with_run_project(&sub.key, sub.actor, |tx, project| {
            if project != sub.project || scope(tx, project, sub.actor, sub.issue_id)? != sub.scope {
                return Err(Error::Unauthorized);
            }
            issues::require_project_issue(tx, project, &sub.issue_id.to_string())?;
            op(tx)
        })
    }

    pub(crate) fn check_run_issue_watch(&mut self, sub: &Subscription) -> Result<()> {
        self.with_live_run_issue(sub, |_| Ok(()))
    }

    pub(crate) fn run_issue_watch_page(
        &mut self,
        sub: &Subscription,
        after: i64,
        ceiling: Option<i64>,
    ) -> Result<Page> {
        let seed = self.keys.issue_watch_cursor_seed();
        self.with_live_run_issue(sub, |tx| {
            let scanned = activity::page_end(tx, after, ceiling)?;
            let mut events = Vec::new();
            if scanned > after {
                let mut statement = tx.prepare_cached(&format!(
                    "SELECT sequence,timestamp,kind,issue_version,workflow_state FROM activity
                     WHERE sequence>?1 AND sequence<=?2 AND issue_id=?3
                     AND (kind IN ({ISSUE_CHANGES}) OR (run_id=?4 AND kind IN (
                          'issue_claimed','claim_revoked','claim_expired','claim_stalled','claim_handoff_confirmed')))
                     UNION ALL
                     SELECT r.sequence,a.timestamp,r.kind,r.issue_version,r.workflow_state
                     FROM activity_related r JOIN activity a ON a.sequence=r.sequence
                     WHERE r.sequence>?1 AND r.sequence<=?2 AND r.issue_id=?3
                     AND a.issue_id IS NOT r.issue_id AND r.kind IN ({ISSUE_CHANGES})
                     ORDER BY sequence",
                ))?;
                let mut rows = statement.query(params![after, scanned, sub.issue_id.to_string(), sub.actor.0.to_string()])?;
                while let Some(row) = rows.next()? {
                    let through = seal(&seed, &sub.scope, row.get(0)?)?;
                    events.push((RunIssueChange {
                        timestamp: row.get(1)?,
                        kind: row.get(2)?,
                        issue_id: sub.issue_id,
                        issue_version: row.get(3)?,
                        workflow_state: row.get::<_, Option<String>>(4)?.map(WorkflowStateId::from),
                    }, through));
                }
            }
            Ok(Page { scanned, events })
        })
    }
}
